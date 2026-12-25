//! Our own engine for the upscaling network on the graphics card: Vulkan with
//! matrix cores, and shaders that are compiled beforehand (`assets/shaders`).
//! ncnn needs about 90 ns for a pixel on the RTX 3060, this about 26: the 16
//! middle layers are one pass each, the first and last layers read and write
//! packed samples, and the brightness correction is part of the last passes.
//!
//! Only cards that list the matrices that the shaders are written for run it
//! (`fit`); on the others ncnn goes on as before. The network's numbers are
//! uploaded once, the buffers are made for the largest tile and kept, and the
//! picture crosses the bus as the packed samples that it is.

use crate::gpu::{Candidate, Driver, Gpu, GpuKind, lock_card, order};
use crate::model::{self, Layer};
use crate::upscale::{
    Borders, EDGE, Frame, PAD, Rect, Sample, Scale, interleave, planes, three, three_mut,
};
use crate::upscale_cpu;
use crate::worker::{self, Limit};
use anyhow::{Context, Result, anyhow, bail};
use ash::vk;
use rayon::prelude::*;
use std::ffi::CStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// What a card must be able to do
// ---------------------------------------------------------------------------

const AMD: u32 = 0x1002;
const NVIDIA: u32 = 0x10de;
/// The shaders are written for subgroups of 32 invocations.
const SUBGROUP: u32 = 32;

/// One size of matrix that a card lists (`VkCooperativeMatrixPropertiesKHR`).
#[derive(Clone, Copy)]
struct Shape {
    m: u32,
    n: u32,
    k: u32,
    a: vk::ComponentTypeKHR,
    b: vk::ComponentTypeKHR,
    c: vk::ComponentTypeKHR,
    result: vk::ComponentTypeKHR,
    scope: vk::ScopeKHR,
    saturating: bool,
}

/// The features that the shaders use, which must be there and are the only ones
/// that the device is made with.
#[derive(Clone, Copy, Debug, Default)]
struct Features {
    cooperative_matrix: bool,
    storage_16: bool,
    storage_8: bool,
    float16: bool,
    int8: bool,
    int16: bool,
    scalar_layout: bool,
    memory_model: bool,
    subgroup_size_control: bool,
    full_subgroups: bool,
}

/// What `fit` asks of a card, as plain data, so that it can be tested with cards
/// that nobody here owns.
#[derive(Clone)]
struct Abilities {
    api: u32,
    vendor: u32,
    driver: Driver,
    software: bool,
    matrix_extension: bool,
    push_descriptor: bool,
    features: Features,
    /// Matrices are allowed in compute shaders.
    matrix_in_compute: bool,
    /// The smallest and the largest subgroup.
    subgroup: (u32, u32),
    can_require_subgroup: bool,
    shapes: Vec<Shape>,
    shared_memory: u32,
    invocations: u32,
    buffer_range: u64,
}

/// How the shaders are set up for a card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Plan {
    /// Rows of 16 pixels that a subgroup makes in the middle layers.
    rows: usize,
    /// The pipelines have to ask for the subgroup size: where the driver cannot be
    /// asked, it only has the one.
    require_subgroup: bool,
}

/// Whether the engine runs on a card, and how, or what is missing.
fn fit(card: &Abilities) -> Result<Plan, &'static str> {
    if card.api < vk::API_VERSION_1_3 {
        return Err("Vulkan 1.3");
    }
    if card.software {
        return Err("a card that is not software");
    }
    // The other drivers of AMD's cards list matrices that they only emulate.
    if card.vendor == AMD && card.driver != Driver::Radv {
        return Err("RADV, the driver of AMD's cards");
    }
    if !card.matrix_extension {
        return Err("VK_KHR_cooperative_matrix");
    }
    if !card.push_descriptor {
        return Err("VK_KHR_push_descriptor");
    }
    let f = card.features;
    for (present, name) in [
        (f.cooperative_matrix, "cooperativeMatrix"),
        (f.storage_16, "storageBuffer16BitAccess"),
        (f.storage_8, "storageBuffer8BitAccess"),
        (f.float16, "shaderFloat16"),
        (f.int8, "shaderInt8"),
        (f.int16, "shaderInt16"),
        (f.scalar_layout, "scalarBlockLayout"),
        (f.memory_model, "vulkanMemoryModel"),
        (f.subgroup_size_control, "subgroupSizeControl"),
        (f.full_subgroups, "computeFullSubgroups"),
    ] {
        if !present {
            return Err(name);
        }
    }
    if !card.matrix_in_compute {
        return Err("matrices in compute shaders");
    }
    let (least, most) = card.subgroup;
    let require_subgroup = if (least..=most).contains(&SUBGROUP) && card.can_require_subgroup {
        true
    } else if least == SUBGROUP && most == SUBGROUP {
        // NVK cannot be asked for a size, but it has only this one.
        false
    } else {
        return Err("subgroups of 32");
    };
    // 16 x 16 x 16, sums and results in 16 bits (middle layers) and in 32 (ends).
    let shape = |sums: vk::ComponentTypeKHR| {
        card.shapes.iter().any(|s| {
            (s.m, s.n, s.k) == (16, 16, 16)
                && s.a == vk::ComponentTypeKHR::FLOAT16
                && s.b == vk::ComponentTypeKHR::FLOAT16
                && s.c == sums
                && s.result == sums
                && s.scope == vk::ScopeKHR::SUBGROUP
                && !s.saturating
        })
    };
    if !shape(vk::ComponentTypeKHR::FLOAT16) || !shape(vk::ComponentTypeKHR::FLOAT32) {
        return Err("16x16x16 matrices of 16-bit floats");
    }
    if card.shared_memory < 32 << 10 {
        return Err("32 KB of shared memory");
    }
    if card.invocations < 256 {
        return Err("256 invocations in a workgroup");
    }
    if card.buffer_range < 1 << 30 {
        return Err("buffers of 1 GB");
    }
    // AMD's compiler spills registers with 8 rows, and a spill is 3 times slower.
    let rows = if card.vendor == NVIDIA { 8 } else { 4 };
    Ok(Plan {
        rows,
        require_subgroup,
    })
}

/// The family of the one queue: graphics and compute, as the compute-only family
/// of NVIDIA's cards stalled.
fn queue_family(families: &[vk::QueueFamilyProperties]) -> Option<u32> {
    let has = |flags: vk::QueueFlags| families.iter().position(|f| f.queue_flags.contains(flags));
    has(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
        .or_else(|| has(vk::QueueFlags::COMPUTE))
        .map(|family| family as u32)
}

// ---------------------------------------------------------------------------
// The loader, the instance and the cards
// ---------------------------------------------------------------------------

/// A device and what is known of it without opening it.
struct Card {
    physical: vk::PhysicalDevice,
    properties: vk::PhysicalDeviceProperties,
    memory: vk::PhysicalDeviceMemoryProperties,
    abilities: Abilities,
    /// The largest block of memory.
    max_allocation: u64,
    /// VK_EXT_memory_budget is there.
    budget: bool,
    gpu: Gpu,
}

/// The loader, the instance and the cards. Everything that is made from them
/// holds one, so the last to go destroys the instance.
pub struct Vulkan {
    entry: ash::Entry,
    instance: ash::Instance,
    cards: Vec<Card>,
}

impl Vulkan {
    pub fn start() -> Result<Arc<Self>> {
        let _watch = worker::watch(Limit::CardStart);
        worker::break_at("start");
        // SAFETY: loading the library runs its start-up code, which is ordinary
        // C initialisation.
        let entry = unsafe { ash::Entry::load() }.context("There is no Vulkan driver.")?;
        // SAFETY: a call of the loader that needs nothing.
        let version = unsafe { entry.try_enumerate_instance_version() };
        let newer = version.is_ok_and(|v| v.is_some_and(|v| v >= vk::API_VERSION_1_1));
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        // SAFETY: the info lives through the call; no layers and no extensions.
        let instance = unsafe {
            entry.create_instance(
                &vk::InstanceCreateInfo::default().application_info(&app),
                None,
            )
        }
        .context("Vulkan could not start.")?;
        let mut vulkan = Self {
            entry,
            instance,
            cards: Vec::new(),
        };
        // SAFETY: the instance is alive.
        let physical = unsafe { vulkan.instance.enumerate_physical_devices() }
            .context("Vulkan could not list the cards.")?;
        vulkan.cards = physical
            .into_iter()
            .enumerate()
            .map(|(index, physical)| vulkan.inspect(physical, index, newer))
            .collect();
        Ok(Arc::new(vulkan))
    }

    /// Asks a device what it can do. It is not opened.
    fn inspect(&self, physical: vk::PhysicalDevice, index: usize, newer: bool) -> Card {
        let instance = &self.instance;
        // SAFETY: `physical` came from this instance, and every structure that is
        // chained is one that the device's version or extensions know.
        unsafe {
            let properties = instance.get_physical_device_properties(physical);
            let api = properties.api_version;
            let extensions = instance
                .enumerate_device_extension_properties(physical)
                .unwrap_or_default();
            let has = |name: &CStr| {
                extensions
                    .iter()
                    .any(|e| e.extension_name_as_c_str() == Ok(name))
            };
            let matrix_extension = has(c"VK_KHR_cooperative_matrix");

            let mut v11 = vk::PhysicalDeviceVulkan11Features::default();
            let mut v12 = vk::PhysicalDeviceVulkan12Features::default();
            let mut v13 = vk::PhysicalDeviceVulkan13Features::default();
            let mut coop = vk::PhysicalDeviceCooperativeMatrixFeaturesKHR::default();
            let mut int16 = false;
            if newer && api >= vk::API_VERSION_1_2 {
                let mut f2 = vk::PhysicalDeviceFeatures2::default()
                    .push_next(&mut v11)
                    .push_next(&mut v12);
                if api >= vk::API_VERSION_1_3 {
                    f2 = f2.push_next(&mut v13);
                }
                if matrix_extension {
                    f2 = f2.push_next(&mut coop);
                }
                instance.get_physical_device_features2(physical, &mut f2);
                int16 = f2.features.shader_int16 != 0;
            }
            let features = Features {
                cooperative_matrix: coop.cooperative_matrix != 0,
                storage_16: v11.storage_buffer16_bit_access != 0,
                storage_8: v12.storage_buffer8_bit_access != 0,
                float16: v12.shader_float16 != 0,
                int8: v12.shader_int8 != 0,
                int16,
                scalar_layout: v12.scalar_block_layout != 0,
                memory_model: v12.vulkan_memory_model != 0,
                subgroup_size_control: v13.subgroup_size_control != 0,
                full_subgroups: v13.compute_full_subgroups != 0,
            };

            let mut driver = vk::PhysicalDeviceDriverProperties::default();
            let mut size = vk::PhysicalDeviceSubgroupSizeControlProperties::default();
            let mut three = vk::PhysicalDeviceMaintenance3Properties::default();
            let mut matrix = vk::PhysicalDeviceCooperativeMatrixPropertiesKHR::default();
            if newer {
                let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut three);
                if api >= vk::API_VERSION_1_2 {
                    p2 = p2.push_next(&mut driver);
                }
                if api >= vk::API_VERSION_1_3 {
                    p2 = p2.push_next(&mut size);
                }
                if matrix_extension {
                    p2 = p2.push_next(&mut matrix);
                }
                instance.get_physical_device_properties2(physical, &mut p2);
            }
            // The shapes only where the feature bit is there: some drivers list
            // them without it, and some fail the question.
            let shapes = if matrix_extension && features.cooperative_matrix {
                let ask = ash::khr::cooperative_matrix::Instance::new(&self.entry, instance);
                ask.get_physical_device_cooperative_matrix_properties(physical)
                    .unwrap_or_default()
                    .iter()
                    .map(|s| Shape {
                        m: s.m_size,
                        n: s.n_size,
                        k: s.k_size,
                        a: s.a_type,
                        b: s.b_type,
                        c: s.c_type,
                        result: s.result_type,
                        scope: s.scope,
                        saturating: s.saturating_accumulation != 0,
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let limits = properties.limits;
            let abilities = Abilities {
                api,
                vendor: properties.vendor_id,
                driver: if api >= vk::API_VERSION_1_2 {
                    Driver::from_id(driver.driver_id.as_raw() as u32)
                } else {
                    Driver::Other(0)
                },
                software: properties.device_type == vk::PhysicalDeviceType::CPU,
                matrix_extension,
                push_descriptor: has(c"VK_KHR_push_descriptor"),
                features,
                matrix_in_compute: matrix
                    .cooperative_matrix_supported_stages
                    .contains(vk::ShaderStageFlags::COMPUTE),
                subgroup: (size.min_subgroup_size, size.max_subgroup_size),
                can_require_subgroup: size
                    .required_subgroup_size_stages
                    .contains(vk::ShaderStageFlags::COMPUTE),
                shapes,
                shared_memory: limits.max_compute_shared_memory_size,
                invocations: limits.max_compute_work_group_invocations,
                buffer_range: u64::from(limits.max_storage_buffer_range),
            };
            let half = features.float16;
            let gpu = Gpu {
                index: index as i32,
                kind: match properties.device_type {
                    vk::PhysicalDeviceType::DISCRETE_GPU => GpuKind::Discrete,
                    vk::PhysicalDeviceType::INTEGRATED_GPU => GpuKind::Integrated,
                    vk::PhysicalDeviceType::VIRTUAL_GPU => GpuKind::Virtual,
                    _ => GpuKind::Processor,
                },
                memory: 0,
                vendor: properties.vendor_id,
                device: properties.device_id,
                name: properties.device_name_as_c_str().map_or_else(
                    |_| String::new(),
                    |name| name.to_string_lossy().into_owned(),
                ),
                driver: abilities.driver,
                driver_version: properties.driver_version,
                half,
                matrix: half && matrix_extension && features.cooperative_matrix,
                engine: fit(&abilities).is_ok(),
            };
            Card {
                physical,
                properties,
                memory: instance.get_physical_device_memory_properties(physical),
                max_allocation: three.max_memory_allocation_size,
                budget: has(c"VK_EXT_memory_budget"),
                abilities,
                gpu,
            }
        }
    }

    /// Every device, software ones too.
    pub fn cards(&self) -> Vec<Gpu> {
        self.cards.iter().map(|card| card.gpu.clone()).collect()
    }

    /// The cards to try, best first, without their memory (see `with_memory`).
    pub fn usable(&self) -> Vec<Gpu> {
        let candidates: Vec<Candidate> = self.cards.iter().map(|c| c.gpu.candidate()).collect();
        order(&candidates)
            .into_iter()
            .map(|index| self.cards[index].gpu.clone())
            .collect()
    }

    /// `gpu` with the graphics memory that may be used filled in.
    pub fn with_memory(&self, gpu: &Gpu) -> Gpu {
        let mut gpu = gpu.clone();
        if let Some(card) = self.find(&gpu) {
            gpu.memory = room(&self.instance, card.physical, card.budget);
        }
        gpu
    }

    /// `gpu` as it is now, after the instance was made again: it may have another
    /// place in the list.
    pub fn same_card(&self, gpu: &Gpu) -> Option<Gpu> {
        self.find(gpu).map(|card| card.gpu.clone())
    }

    /// The card that `gpu` is now: its old place if that is still the same card,
    /// as there may be two of a kind.
    fn find(&self, gpu: &Gpu) -> Option<&Card> {
        let same =
            |card: &&Card| card.gpu.candidate() == gpu.candidate() && card.gpu.name == gpu.name;
        let mut alike = self.cards.iter().filter(same);
        let first = alike.clone().find(|card| card.gpu.index == gpu.index);
        first.or_else(|| alike.next())
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        let _watch = worker::watch(Limit::CardStart);
        // SAFETY: everything that was made from the instance holds a count of it,
        // so nothing is left.
        unsafe { self.instance.destroy_instance(None) };
    }
}

/// What may still be taken of the card's memory, in bytes: the budget that the
/// driver names, or half of the largest heap.
fn room(instance: &ash::Instance, physical: vk::PhysicalDevice, budget: bool) -> u64 {
    let _watch = worker::watch(Limit::CardStart);
    // SAFETY: `physical` came from this instance.
    unsafe {
        let mut b = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
        let mut m = vk::PhysicalDeviceMemoryProperties2::default();
        if budget {
            m = m.push_next(&mut b);
        }
        instance.get_physical_device_memory_properties2(physical, &mut m);
        let heaps = m.memory_properties;
        (0..heaps.memory_heap_count as usize)
            .filter(|&i| {
                heaps.memory_heaps[i]
                    .flags
                    .contains(vk::MemoryHeapFlags::DEVICE_LOCAL)
            })
            .map(|i| {
                if budget {
                    b.heap_budget[i].saturating_sub(b.heap_usage[i])
                } else {
                    heaps.memory_heaps[i].size / 2
                }
            })
            .max()
            .unwrap_or(0)
    }
}

// ---------------------------------------------------------------------------
// Memory
// ---------------------------------------------------------------------------

/// A buffer with its own block of memory.
struct Buffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: u64,
    /// Where the processor sees it: only staging buffers are mapped.
    mapped: *mut u8,
}

// SAFETY: the pointer is the start of mapped memory that the buffer owns, and a
// buffer is only used by one thread at a time (a slot, or the turn).
unsafe impl Send for Buffer {}
unsafe impl Sync for Buffer {}

/// What buffers are made of.
struct Memory {
    properties: vk::PhysicalDeviceMemoryProperties,
    max_allocation: u64,
    buffer_range: u64,
}

impl Memory {
    /// The first memory type among those that the buffer allows that has all of
    /// `want` and none of `avoid`.
    fn kind(
        &self,
        bits: u32,
        want: vk::MemoryPropertyFlags,
        avoid: vk::MemoryPropertyFlags,
    ) -> Option<u32> {
        (0..self.properties.memory_type_count).find(|&i| {
            let flags = self.properties.memory_types[i as usize].property_flags;
            bits & (1 << i) != 0 && flags.contains(want) && !flags.intersects(avoid)
        })
    }

    /// A size rounded up, so that tiles that differ by a pixel need no new buffer.
    fn rounded(bytes: u64) -> u64 {
        let unit = if bytes >= 64 << 20 { 4 << 20 } else { 1 << 20 };
        bytes.next_multiple_of(unit)
    }

    /// Whether a buffer of this size is within what the card allows at all.
    fn check(&self, size: u64) -> Result<()> {
        if size > self.buffer_range || size > self.max_allocation {
            bail!("The tile is too large for this graphics card.");
        }
        Ok(())
    }

    /// Memory of the card that the processor cannot reach (the part of it that it
    /// can reach is small on many cards), or the staging buffers for the copies
    /// to and from it: cached host memory, which is fast to read.
    fn make(&self, device: &ash::Device, bytes: u64, staging: bool) -> Result<Buffer> {
        use vk::MemoryPropertyFlags as F;
        let size = Self::rounded(bytes);
        self.check(size)?;
        let usage = vk::BufferUsageFlags::STORAGE_BUFFER
            | vk::BufferUsageFlags::TRANSFER_SRC
            | vk::BufferUsageFlags::TRANSFER_DST;
        let info = vk::BufferCreateInfo::default().size(size).usage(usage);
        // SAFETY: the infos live through the calls, the buffer is destroyed on
        // every path that does not return it, and a mapped block is the one that
        // belongs to the buffer.
        unsafe {
            let buffer = device
                .create_buffer(&info, None)
                .context("The graphics card ran out of memory.")?;
            let need = device.get_buffer_memory_requirements(buffer);
            let kind = if staging {
                let host = F::HOST_VISIBLE | F::HOST_COHERENT;
                [
                    (host | F::HOST_CACHED, F::DEVICE_LOCAL),
                    (host | F::HOST_CACHED, F::empty()),
                    (host, F::DEVICE_LOCAL),
                    (host, F::empty()),
                ]
            } else {
                [
                    (F::DEVICE_LOCAL, F::HOST_VISIBLE),
                    (F::DEVICE_LOCAL, F::empty()),
                    (F::empty(), F::empty()),
                    (F::empty(), F::empty()),
                ]
            }
            .into_iter()
            .find_map(|(want, avoid)| self.kind(need.memory_type_bits, want, avoid));
            let Some(kind) = kind else {
                device.destroy_buffer(buffer, None);
                bail!("The graphics card has no memory for this.");
            };
            let allocate = vk::MemoryAllocateInfo::default()
                .allocation_size(need.size)
                .memory_type_index(kind);
            let memory = match device.allocate_memory(&allocate, None) {
                Ok(memory) => memory,
                Err(err) => {
                    device.destroy_buffer(buffer, None);
                    return Err(anyhow!(err).context("The graphics card ran out of memory."));
                }
            };
            let bound = device.bind_buffer_memory(buffer, memory, 0).and_then(|()| {
                if staging {
                    device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                } else {
                    Ok(std::ptr::null_mut())
                }
            });
            match bound {
                Ok(mapped) => Ok(Buffer {
                    buffer,
                    memory,
                    size,
                    mapped: mapped.cast(),
                }),
                Err(err) => {
                    device.destroy_buffer(buffer, None);
                    device.free_memory(memory, None);
                    Err(anyhow!(err).context("The graphics card ran out of memory."))
                }
            }
        }
    }

    /// Makes `slot` hold a buffer of at least `bytes`: the old one goes first if
    /// it is too small. When the new one cannot be made the slot stays empty and
    /// the next try starts afresh.
    fn grow(
        &self,
        device: &ash::Device,
        slot: &mut Option<Buffer>,
        bytes: u64,
        staging: bool,
    ) -> Result<vk::Buffer> {
        if slot.as_ref().is_none_or(|buffer| buffer.size < bytes) {
            if let Some(old) = slot.take() {
                free(device, old);
            }
            *slot = Some(self.make(device, bytes, staging)?);
        }
        Ok(slot.as_ref().map_or(vk::Buffer::null(), |b| b.buffer))
    }
}

fn free(device: &ash::Device, buffer: Buffer) {
    // SAFETY: the card does not use it any more (the callers wait first).
    unsafe {
        device.destroy_buffer(buffer.buffer, None);
        device.free_memory(buffer.memory, None);
    }
}

// ---------------------------------------------------------------------------
// The shaders and their pipelines
// ---------------------------------------------------------------------------

macro_rules! spirv {
    ($name:literal) => {
        include_bytes!(concat!("../assets/shaders/spirv/", $name, ".spv")) as &[u8]
    };
}

/// All the compiled shaders, for the version.
const SHADERS: [&[u8]; 13] = [
    spirv!("ring"),
    spirv!("first-8"),
    spirv!("first-16"),
    spirv!("middle-8"),
    spirv!("middle-4"),
    spirv!("last-2"),
    spirv!("last-4"),
    spirv!("error-2"),
    spirv!("error-4"),
    spirv!("compose-2-8"),
    spirv!("compose-2-16"),
    spirv!("compose-4-8"),
    spirv!("compose-4-16"),
];

/// Says which shaders made a result: one that an older version made is not
/// trusted. FNV-1a over all of them.
pub fn version() -> String {
    let hash = SHADERS
        .iter()
        .flat_map(|code| code.iter())
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{hash:016x}")
}

// The places of the pipelines of one scale.
const RING: usize = 0;
const FIRST: usize = 1; // and one for 16 bits
const MIDDLE: usize = 3;
const LAST: usize = 4;
const ERROR: usize = 5;
const COMPOSE: usize = 6; // and one for 16 bits
const PIPELINES: usize = 8;

/// The shaders of a scale in the order above, and whether each is a matrix
/// shader.
fn shaders(scale: Scale, rows: usize) -> [(&'static [u8], bool); PIPELINES] {
    let by_scale = |two, four| if scale == Scale::Two { two } else { four };
    [
        (spirv!("ring"), false),
        (spirv!("first-8"), true),
        (spirv!("first-16"), true),
        (
            if rows == 8 {
                spirv!("middle-8")
            } else {
                spirv!("middle-4")
            },
            true,
        ),
        (by_scale(spirv!("last-2"), spirv!("last-4")), true),
        (by_scale(spirv!("error-2"), spirv!("error-4")), false),
        (
            by_scale(spirv!("compose-2-8"), spirv!("compose-4-8")),
            false,
        ),
        (
            by_scale(spirv!("compose-2-16"), spirv!("compose-4-16")),
            false,
        ),
    ]
}

/// The words of the push constants of `common.glsl`.
const PUSH_WORDS: usize = 14;

/// Our pipeline cache file of a card: in `$XDG_CACHE_HOME` if that is set and
/// absolute, else in `~/.cache`. Not in tests: they must not write the user's.
fn cache_path(properties: &vk::PhysicalDeviceProperties) -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let base =
        absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|home| home.join(".cache")))?;
    Some(base.join("hyprland-converter").join(format!(
        "pipelines-{:04x}-{:04x}.bin",
        properties.vendor_id, properties.device_id
    )))
}

/// The saved pipeline cache, only if it was made by this device and driver. A
/// driver need not survive foreign or damaged data.
fn load_cache(path: &Path, properties: &vk::PhysicalDeviceProperties) -> Vec<u8> {
    let Ok(mut file) = std::fs::read(path) else {
        return Vec::new();
    };
    // Our own trailer: a checksum of the driver's bytes, so that a damaged file is
    // never handed to the driver (its header check covers 32 bytes only).
    if file.len() < 40 || file.len() > 64 << 20 {
        return Vec::new();
    }
    let sum = u64::from_le_bytes(
        file.split_off(file.len() - 8)
            .try_into()
            .unwrap_or_default(),
    );
    let word = |at: usize| u32::from_le_bytes(file[at..at + 4].try_into().unwrap_or_default());
    let fits = sum == checksum(&file)
        && word(0) >= 32
        && word(4) == 1
        && word(8) == properties.vendor_id
        && word(12) == properties.device_id
        && file[16..32] == properties.pipeline_cache_uuid;
    if fits { file } else { Vec::new() }
}

/// Written beside the file and renamed over it: a reader sees the old or the new.
fn save_cache(path: &Path, mut data: Vec<u8>) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    data.extend_from_slice(&checksum(&data).to_le_bytes());
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let result = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .and_then(|mut file| file.write_all(&data))
        .and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn checksum(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Makes the pipelines, each in a thread of its own: a matrix pipeline takes
/// 0.7 to 3 s when the driver has not seen it yet.
fn make_pipelines(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    cache: vk::PipelineCache,
    plan: Plan,
    scale: Scale,
) -> Result<[vk::Pipeline; PIPELINES]> {
    let _watch = worker::watch(Limit::Load);
    let made: Vec<Result<vk::Pipeline>> = std::thread::scope(|scope| {
        let threads: Vec<_> = shaders(scale, plan.rows)
            .into_iter()
            .map(|(code, matrix)| {
                scope.spawn(move || {
                    make_pipeline(device, layout, cache, code, matrix.then_some(plan))
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|thread| {
                thread
                    .join()
                    .unwrap_or_else(|_| Err(anyhow!("A pipeline failed.")))
            })
            .collect()
    });
    if made.iter().any(Result::is_err) {
        for pipeline in made.iter().flatten() {
            // SAFETY: never used.
            unsafe { device.destroy_pipeline(*pipeline, None) };
        }
        return Err(made
            .into_iter()
            .find_map(Result::err)
            .unwrap_or_else(|| anyhow!("No pipelines.")));
    }
    let pipelines: Vec<vk::Pipeline> = made.into_iter().flatten().collect();
    pipelines.try_into().map_err(|_| anyhow!("No pipelines."))
}

/// A pipeline of the shader `code`. A matrix shader (`matrix` holds the plan)
/// needs whole subgroups, and the size where the driver can be asked.
fn make_pipeline(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    cache: vk::PipelineCache,
    code: &[u8],
    matrix: Option<Plan>,
) -> Result<vk::Pipeline> {
    let words =
        ash::util::read_spv(&mut std::io::Cursor::new(code)).context("A shader is damaged.")?;
    let mut size = vk::PipelineShaderStageRequiredSubgroupSizeCreateInfo::default()
        .required_subgroup_size(SUBGROUP);
    // SAFETY: the infos live through the calls, and the module is not needed once
    // the pipeline is made.
    unsafe {
        let module = device
            .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)
            .context("The graphics card did not take a shader.")?;
        let mut stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(module)
            .name(c"main");
        if let Some(plan) = matrix {
            stage = stage.flags(vk::PipelineShaderStageCreateFlags::REQUIRE_FULL_SUBGROUPS);
            if plan.require_subgroup {
                stage = stage.push_next(&mut size);
            }
        }
        let info = vk::ComputePipelineCreateInfo::default()
            .stage(stage)
            .layout(layout);
        let made = device.create_compute_pipelines(cache, &[info], None);
        device.destroy_shader_module(module, None);
        match made {
            Ok(pipelines) => Ok(pipelines[0]),
            Err((_, err)) => Err(anyhow!(err).context("The graphics card did not take a shader.")),
        }
    }
}

// ---------------------------------------------------------------------------
// The network's numbers
// ---------------------------------------------------------------------------

/// A part of the weights buffer.
#[derive(Clone, Copy, Debug)]
struct Span {
    offset: u64,
    size: u64,
}

/// 16-bit floats one after the other, every part at a multiple of 256 bytes
/// (the most that a card asks of the offset of a storage buffer).
#[derive(Default)]
struct Blob(Vec<u8>);

impl Blob {
    fn add(&mut self, numbers: &[f32]) -> Span {
        self.0.resize(self.0.len().next_multiple_of(256), 0);
        let offset = self.0.len() as u64;
        for &number in numbers {
            self.0
                .extend_from_slice(&model::to_half(number).to_le_bytes());
        }
        Span {
            offset,
            size: self.0.len() as u64 - offset,
        }
    }
}

/// c0 as matrices of 16 x 16: [input chunk 2][output block 4], rows = outputs.
/// An input is a tap and a color, `tap * 3 + color`, the 27 of them padded to 32.
fn first_matrices(layer: &Layer) -> Vec<f32> {
    let mut matrices = vec![0.0; 2 * 4 * 256];
    for output in 0..64 {
        for k in 0..27 {
            let at = ((k / 16) * 4 + output / 16) * 256 + (output % 16) * 16 + k % 16;
            matrices[at] = layer.kernels[(output * 3 + k % 3) * 9 + k / 3];
        }
    }
    matrices
}

/// A convolution from 64 channels as matrices of 16 x 16: [tap][input block]
/// [output block], rows = inputs. Outputs are padded to blocks of 16.
fn conv_matrices(layer: &Layer) -> Vec<f32> {
    let blocks = layer.outputs.div_ceil(16);
    let mut matrices = vec![0.0; 9 * 4 * blocks * 256];
    for (i, &value) in layer.kernels.iter().enumerate() {
        let (tap, input, output) = (i % 9, i / 9 % 64, i / 9 / 64);
        let at =
            ((tap * 4 + input / 16) * blocks + output / 16) * 256 + (input % 16) * 16 + output % 16;
        matrices[at] = value;
    }
    matrices
}

/// What goes beside the matrices: bias and slopes, or the bias padded to blocks.
fn rest(layer: &Layer) -> Vec<f32> {
    let mut rest = layer.bias.clone();
    if layer.slopes.is_empty() {
        rest.resize(layer.outputs.div_ceil(16) * 16, 0.0);
    } else {
        rest.extend_from_slice(&layer.slopes);
    }
    rest
}

/// The weights of all 18 layers on the card, once for the engine.
struct Weights {
    buffer: Buffer,
    /// Matrices and the rest of each layer.
    layers: Vec<(Span, Span)>,
}

// ---------------------------------------------------------------------------
// The engine
// ---------------------------------------------------------------------------

/// What one run needs of the card, with the size of the tile: the buffers are
/// made for the largest one so far, and shared by all the runs.
#[derive(Default)]
struct Work {
    /// The two layer buffers.
    a: Option<Buffer>,
    b: Option<Buffer>,
    /// The last convolution's numbers, and the brightness error.
    r: Option<Buffer>,
    e: Option<Buffer>,
    source: Option<Buffer>,
    out: Option<Buffer>,
}

/// Staging memory and the commands of one run, so that the next frame can be
/// made ready while this one is on the card.
struct Slot {
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    input: Option<Buffer>,
    output: Option<Buffer>,
}

/// The network on one card, for one scale. Runs from several threads take turns
/// on the card, and the other work of a run goes on beside it.
pub struct Engine {
    device: ash::Device,
    push: ash::khr::push_descriptor::Device,
    plan: Plan,
    scale: Scale,
    queue: vk::Queue,
    family: u32,
    memory: Memory,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipelines: [vk::Pipeline; PIPELINES],
    weights: Weights,
    /// Free slots. A run takes one and puts it back, unless the card may still
    /// use it.
    slots: Mutex<Vec<Slot>>,
    /// The buffers, and with them the right to use the queue.
    turn: Mutex<Work>,
    /// The card is lost or hangs: nothing is destroyed any more, as the driver
    /// may not come back from it.
    dead: AtomicBool,
    /// After the device, which is destroyed first.
    vulkan: Arc<Vulkan>,
}

// SAFETY: the handles are numbers, the queue is only used inside `turn`, and a
// slot belongs to one run at a time.
unsafe impl Send for Engine {}
unsafe impl Sync for Engine {}

impl Engine {
    pub fn load(vulkan: &Arc<Vulkan>, gpu: &Gpu, scale: Scale) -> Result<Self> {
        let cache = vulkan
            .find(gpu)
            .and_then(|card| cache_path(&card.properties));
        Self::load_with(vulkan, gpu, scale, cache.as_deref())
    }

    /// Like `load`, with the pipeline cache in `cache_file`.
    fn load_with(
        vulkan: &Arc<Vulkan>,
        gpu: &Gpu,
        scale: Scale,
        cache_file: Option<&Path>,
    ) -> Result<Self> {
        let card = vulkan.find(gpu).context("The graphics card is gone.")?;
        let plan = fit(&card.abilities).map_err(|missing| {
            anyhow!("The graphics card cannot run the upscaler: it needs {missing}.")
        })?;
        let instance = &vulkan.instance;
        // SAFETY: `card.physical` belongs to this instance.
        let families =
            unsafe { instance.get_physical_device_queue_family_properties(card.physical) };
        let family = queue_family(&families).context("The graphics card has no compute queue.")?;
        let device = {
            let _watch = worker::watch(Limit::CardStart);
            create_device(instance, card.physical, family)?
        };
        // From here on a failure destroys what is made, by dropping `engine`.
        let mut engine = Self {
            push: ash::khr::push_descriptor::Device::new(instance, &device),
            // SAFETY: the queue was asked for at creation.
            queue: unsafe { device.get_device_queue(family, 0) },
            device,
            plan,
            scale,
            family,
            memory: Memory {
                properties: card.memory,
                max_allocation: card.max_allocation,
                buffer_range: card.abilities.buffer_range,
            },
            set_layout: vk::DescriptorSetLayout::null(),
            layout: vk::PipelineLayout::null(),
            pipelines: [vk::Pipeline::null(); PIPELINES],
            weights: Weights {
                buffer: Buffer {
                    buffer: vk::Buffer::null(),
                    memory: vk::DeviceMemory::null(),
                    size: 0,
                    mapped: std::ptr::null_mut(),
                },
                layers: Vec::new(),
            },
            slots: Mutex::new(Vec::new()),
            turn: Mutex::new(Work::default()),
            dead: AtomicBool::new(false),
            vulkan: vulkan.clone(),
        };
        engine.make_pipelines(&card.properties, cache_file)?;
        engine.upload_weights()?;
        Ok(engine)
    }

    /// The layouts and the pipelines, with our own cache file.
    fn make_pipelines(
        &mut self,
        properties: &vk::PhysicalDeviceProperties,
        cache_file: Option<&Path>,
    ) -> Result<()> {
        let device = &self.device;
        let bindings: Vec<_> = (0..4)
            .map(|binding| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(binding)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
            .collect();
        let ranges = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
            .size(PUSH_WORDS as u32 * 4)];
        // SAFETY: the infos live through the calls; what is made is destroyed in `drop`.
        unsafe {
            self.set_layout = device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default()
                        .flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
                        .bindings(&bindings),
                    None,
                )
                .context("The graphics card did not take the shaders.")?;
            let sets = [self.set_layout];
            self.layout = device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(&sets)
                        .push_constant_ranges(&ranges),
                    None,
                )
                .context("The graphics card did not take the shaders.")?;
            let saved = cache_file.map_or_else(Vec::new, |path| load_cache(path, properties));
            let cache = device
                .create_pipeline_cache(
                    &vk::PipelineCacheCreateInfo::default().initial_data(&saved),
                    None,
                )
                .context("The graphics card did not take the shaders.")?;
            let made = make_pipelines(device, self.layout, cache, self.plan, self.scale);
            if let (Ok(_), Some(path)) = (&made, cache_file)
                && let Ok(data) = device.get_pipeline_cache_data(cache)
                && data != saved
            {
                // Only a slow start next time if it cannot be written.
                let _ = save_cache(path, data);
            }
            device.destroy_pipeline_cache(cache, None);
            self.pipelines = made?;
        }
        Ok(())
    }

    /// Makes a slot: its staging buffers come when a run needs them.
    fn new_slot(&self) -> Result<Slot> {
        // SAFETY: the infos live through the calls; the objects are destroyed in `drop`.
        unsafe {
            let pool = self
                .device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(self.family)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .context("The graphics card ran out of memory.")?;
            let made = self
                .device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count(1),
                )
                .and_then(|commands| {
                    let fence = self
                        .device
                        .create_fence(&vk::FenceCreateInfo::default(), None);
                    fence.map(|fence| (commands[0], fence))
                });
            match made {
                Ok((command, fence)) => Ok(Slot {
                    pool,
                    command,
                    fence,
                    input: None,
                    output: None,
                }),
                Err(err) => {
                    self.device.destroy_command_pool(pool, None);
                    Err(anyhow!(err).context("The graphics card ran out of memory."))
                }
            }
        }
    }

    /// Puts the numbers of the network on the card, through the staging buffer of
    /// a slot, which is then free for the first run.
    fn upload_weights(&mut self) -> Result<()> {
        let _watch = worker::watch(Limit::Load);
        let layers = model::layers(self.scale)?;
        let mut blob = Blob::default();
        let mut spans = Vec::with_capacity(layers.len());
        for (number, layer) in layers.iter().enumerate() {
            let matrices = if number == 0 {
                first_matrices(layer)
            } else {
                conv_matrices(layer)
            };
            spans.push((blob.add(&matrices), blob.add(&rest(layer))));
        }
        let mut slot = self.new_slot()?;
        let result = self.copy_weights(&mut slot, &blob.0, spans);
        self.slots
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(slot);
        result
    }

    fn copy_weights(
        &mut self,
        slot: &mut Slot,
        bytes: &[u8],
        layers: Vec<(Span, Span)>,
    ) -> Result<()> {
        let size = bytes.len() as u64;
        let device = &self.device;
        let staging = self.memory.grow(device, &mut slot.input, size, true)?;
        let buffer = self.memory.make(device, size, false)?;
        // SAFETY: the staging buffer is mapped and at least `size` long; the
        // commands are recorded, run and waited for here, with the queue to
        // ourselves because `self` is borrowed mutably.
        unsafe {
            let mapped = slot
                .input
                .as_ref()
                .map_or(std::ptr::null_mut(), |b| b.mapped);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped, bytes.len());
            let commands = [slot.command];
            let submit = vk::SubmitInfo::default().command_buffers(&commands);
            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            let recorded = device
                .begin_command_buffer(slot.command, &begin)
                .and_then(|()| {
                    let region = vk::BufferCopy::default().size(size);
                    device.cmd_copy_buffer(slot.command, staging, buffer.buffer, &[region]);
                    device.end_command_buffer(slot.command)
                });
            if let Err(err) = recorded {
                free(device, buffer);
                return Err(anyhow!(err).context("The graphics card did not take the weights."));
            }
            let done = device
                .queue_submit(self.queue, &[submit], slot.fence)
                .and_then(|()| device.wait_for_fences(&[slot.fence], true, u64::MAX))
                .and_then(|()| device.reset_fences(&[slot.fence]));
            if let Err(err) = done {
                // The copy may still run: nothing is destroyed any more.
                self.dead.store(true, Ordering::SeqCst);
                return Err(anyhow!(err).context("The graphics card did not take the weights."));
            }
        }
        self.weights = Weights { buffer, layers };
        Ok(())
    }

    /// Makes the tile `tile` of `frame` larger: `scale` times as wide and high, as
    /// `channels` samples per pixel, row after row. The frame has to be a whole
    /// picture, whose edge is where the tile sees it. Several threads may call
    /// it at once.
    pub fn run<T: Sample>(&self, frame: &Frame<'_, T>, tile: Rect) -> Result<Vec<T>> {
        Ok(self.run_timed(frame, tile)?.0)
    }

    /// Like `run`, and says how long the card took from the submit to the fence,
    /// without the wait for other programs to leave it.
    pub fn run_timed<T: Sample>(
        &self,
        frame: &Frame<'_, T>,
        tile: Rect,
    ) -> Result<(Vec<T>, Duration)> {
        let job = Job::new(frame, tile, self.scale)?;
        let mut slot = self.take_slot()?;
        let result = self.run_in(&mut slot, frame, &job).map(|(pointer, time)| {
            // SAFETY: the card wrote `job.out_bytes` bytes there, and the copy to
            // the staging buffer is done and made visible (a barrier to the host).
            let samples = unsafe { read_samples::<T>(pointer, job.out_bytes / size_of::<T>()) };
            (samples, time)
        });
        // A card that may still use the slot keeps it.
        if !self.dead.load(Ordering::SeqCst) {
            self.slots
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .push(slot);
        }
        result
    }

    fn take_slot(&self) -> Result<Slot> {
        let free = self
            .slots
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .pop();
        free.map_or_else(|| self.new_slot(), Ok)
    }

    /// One run of `job` with `slot`: the staging copy of the frame, the turn on
    /// the card, and the mapped result.
    fn run_in<T: Sample>(
        &self,
        slot: &mut Slot,
        frame: &Frame<'_, T>,
        job: &Job,
    ) -> Result<(*const u8, Duration)> {
        let device = &self.device;
        // Before anything is copied or made: a tile that is too large for the card.
        let size = job.sizes();
        for bytes in [
            size.layer,
            size.r,
            size.e,
            job.source_bytes,
            job.out_bytes as u64,
        ] {
            self.memory.check(Memory::rounded(bytes))?;
        }
        let input = self
            .memory
            .grow(device, &mut slot.input, job.source_bytes, true)?;
        let output = self
            .memory
            .grow(device, &mut slot.output, job.out_bytes as u64, true)?;
        // Before the turn, so that the other worker can use the card meanwhile.
        // SAFETY: the staging buffer is mapped and `source_bytes` long.
        unsafe {
            job.copy_source(
                frame,
                slot.input
                    .as_ref()
                    .map_or(std::ptr::null_mut(), |b| b.mapped),
            )
        };

        let mut work = self.turn.lock().unwrap_or_else(|err| err.into_inner());
        // One run at a time on the card across programs, and the watchdog for a
        // driver that hangs. The wait for the turn is not counted.
        let _card = lock_card();
        let _watch = worker::watch(Limit::Run);
        // Another thread found the card lost while this one waited for the turn.
        if self.dead.load(Ordering::SeqCst) {
            bail!("The graphics card failed.");
        }
        worker::on_run()?;
        let buffers = self.prepare(&mut work, job)?;
        // SAFETY: the buffers and the pipelines live as long as `self`; the
        // slot's command buffer is ours; the queue is used under `turn`.
        unsafe {
            self.record(slot.command, job, &buffers, (input, output))?;
            let commands = [slot.command];
            let submit = vk::SubmitInfo::default().command_buffers(&commands);
            let start = Instant::now();
            if let Err(err) = device.queue_submit(self.queue, &[submit], slot.fence) {
                // Nothing was submitted, so only a lost card is the end of it.
                if err == vk::Result::ERROR_DEVICE_LOST {
                    self.dead.store(true, Ordering::SeqCst);
                }
                return Err(anyhow!(err).context("The graphics card failed."));
            }
            let waited = device.wait_for_fences(&[slot.fence], true, u64::MAX);
            let time = start.elapsed();
            if let Err(err) = waited {
                // Nothing is destroyed any more, as the card may still be at work.
                self.dead.store(true, Ordering::SeqCst);
                return Err(anyhow!(err).context("The graphics card failed."));
            }
            device
                .reset_fences(&[slot.fence])
                .context("The graphics card failed.")?;
            Ok((
                slot.output.as_ref().map_or(std::ptr::null(), |b| b.mapped),
                time,
            ))
        }
    }

    /// Makes the buffers large enough for `job`.
    fn prepare(&self, work: &mut Work, job: &Job) -> Result<Buffers> {
        let (device, memory) = (&self.device, &self.memory);
        let size = job.sizes();
        let grow = |slot: &mut Option<Buffer>, bytes: u64| memory.grow(device, slot, bytes, false);
        Ok(Buffers {
            a: grow(&mut work.a, size.layer)?,
            b: grow(&mut work.b, size.layer)?,
            r: grow(&mut work.r, size.r)?,
            e: grow(&mut work.e, size.e)?,
            source: grow(&mut work.source, job.source_bytes)?,
            out: grow(&mut work.out, job.out_bytes as u64)?,
        })
    }

    /// The passes of a run, in order: the ring, the first layer, the 16 middle
    /// ones, the last, the error, and the finished samples.
    fn steps(&self, job: &Job, buffers: &Buffers) -> Vec<Step> {
        let size = job.sizes();
        let whole = |buffer: vk::Buffer, range: u64| vk::DescriptorBufferInfo {
            buffer,
            offset: 0,
            range: range.next_multiple_of(4),
        };
        let weights = |(matrices, rest): (Span, Span)| {
            let at = |span: Span| vk::DescriptorBufferInfo {
                buffer: self.weights.buffer.buffer,
                offset: span.offset,
                range: span.size,
            };
            [at(matrices), at(rest)]
        };
        let (w, h) = (job.width as u32, job.height as u32);
        let bits = usize::from(job.bits == 16);
        let (a, b) = (whole(buffers.a, size.layer), whole(buffers.b, size.layer));
        let source = whole(buffers.source, job.source_bytes);
        let (r, e) = (whole(buffers.r, size.r), whole(buffers.e, size.e));
        let pipelines = &self.pipelines;
        let layers = &self.weights.layers;
        let step = |pipeline: usize, buffers: &[vk::DescriptorBufferInfo], groups: [u32; 2]| Step {
            pipeline: pipelines[pipeline],
            buffers: buffers.to_vec(),
            groups,
        };
        let [first_w, first_r] = weights(layers[0]);
        let mut steps = vec![
            step(RING, &[a, b], [(2 * job.push[12] + 2 * h).div_ceil(64), 1]),
            step(
                FIRST + bits,
                &[source, a, first_w, first_r],
                [w / 16, h / 4],
            ),
        ];
        for (i, &layer) in layers[1..17].iter().enumerate() {
            let [matrices, rest] = weights(layer);
            let (from, to) = if i % 2 == 0 { (a, b) } else { (b, a) };
            steps.push(step(
                MIDDLE,
                &[from, to, matrices, rest],
                [w / 16, h / self.plan.rows as u32],
            ));
        }
        let [last_w, last_r] = weights(layers[17]);
        steps.push(step(LAST, &[a, r, last_w, last_r], [w / 16, h / 4]));
        steps.push(step(ERROR, &[r, e], [w.div_ceil(64), h]));
        let out = whole(buffers.out, job.out_bytes as u64);
        let (tw, th) = (job.tile.width as u32, job.tile.height as u32);
        steps.push(step(
            COMPOSE + bits,
            &[source, r, e, out],
            [tw.div_ceil(16), th.div_ceil(16)],
        ));
        steps
    }

    /// Records a run: the frame goes in, the passes follow with a barrier between
    /// every two, and the result comes out. The first barrier is against
    /// everything before it, so that two runs never overlap on the card.
    ///
    /// # Safety
    /// `command` is not in use, and the buffers are what `prepare` made for `job`.
    unsafe fn record(
        &self,
        command: vk::CommandBuffer,
        job: &Job,
        buffers: &Buffers,
        (input, output): (vk::Buffer, vk::Buffer),
    ) -> Result<()> {
        use vk::{AccessFlags as A, PipelineStageFlags as S};
        let d = &self.device;
        let barrier = |from: (S, A), to: (S, A)| {
            let memory = vk::MemoryBarrier::default()
                .src_access_mask(from.1)
                .dst_access_mask(to.1);
            // SAFETY: recording into `command`, as the caller says.
            unsafe {
                d.cmd_pipeline_barrier(
                    command,
                    from.0,
                    to.0,
                    vk::DependencyFlags::empty(),
                    &[memory],
                    &[],
                    &[],
                )
            };
        };
        let compute = (S::COMPUTE_SHADER, A::SHADER_WRITE);
        let into_compute = (S::COMPUTE_SHADER, A::SHADER_READ | A::SHADER_WRITE);
        // SAFETY: as above.
        unsafe {
            d.begin_command_buffer(
                command,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            barrier(
                (S::ALL_COMMANDS, A::MEMORY_WRITE),
                (S::ALL_COMMANDS, A::MEMORY_READ | A::MEMORY_WRITE),
            );
            let copy = |from: vk::Buffer, to: vk::Buffer, bytes: u64| {
                d.cmd_copy_buffer(command, from, to, &[vk::BufferCopy::default().size(bytes)]);
            };
            copy(input, buffers.source, job.source_bytes);
            barrier((S::TRANSFER, A::TRANSFER_WRITE), into_compute);
            let push: Vec<u8> = job
                .push
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect();
            for (number, step) in self.steps(job, buffers).iter().enumerate() {
                if number > 0 {
                    barrier(compute, into_compute);
                }
                d.cmd_bind_pipeline(command, vk::PipelineBindPoint::COMPUTE, step.pipeline);
                let infos: Vec<[vk::DescriptorBufferInfo; 1]> =
                    step.buffers.iter().map(|&info| [info]).collect();
                let writes: Vec<vk::WriteDescriptorSet> = infos
                    .iter()
                    .enumerate()
                    .map(|(binding, info)| {
                        vk::WriteDescriptorSet::default()
                            .dst_binding(binding as u32)
                            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                            .buffer_info(info)
                    })
                    .collect();
                self.push.cmd_push_descriptor_set(
                    command,
                    vk::PipelineBindPoint::COMPUTE,
                    self.layout,
                    0,
                    &writes,
                );
                d.cmd_push_constants(
                    command,
                    self.layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    &push,
                );
                d.cmd_dispatch(command, step.groups[0], step.groups[1], 1);
            }
            barrier(compute, (S::TRANSFER, A::TRANSFER_READ));
            copy(buffers.out, output, job.out_bytes as u64);
            barrier((S::TRANSFER, A::TRANSFER_WRITE), (S::HOST, A::HOST_READ));
            d.end_command_buffer(command)?;
        }
        Ok(())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if self.dead.load(Ordering::SeqCst) {
            // The card may be at work, or gone, and the driver may block in any
            // call: leave it all, and the instance, to the end of the process.
            std::mem::forget(self.vulkan.clone());
            return;
        }
        let _watch = worker::watch(Limit::CardStart);
        let d = &self.device;
        // SAFETY: after the wait nothing uses what is destroyed, and no run is
        // going on, as the engine is dropped. The null handles of an engine that
        // was not finished are ignored by Vulkan.
        unsafe {
            let _ = d.device_wait_idle();
            for slot in self
                .slots
                .get_mut()
                .unwrap_or_else(|err| err.into_inner())
                .drain(..)
            {
                d.destroy_fence(slot.fence, None);
                d.destroy_command_pool(slot.pool, None);
                slot.input
                    .into_iter()
                    .chain(slot.output)
                    .for_each(|buffer| free(d, buffer));
            }
            let work = std::mem::take(self.turn.get_mut().unwrap_or_else(|err| err.into_inner()));
            [work.a, work.b, work.r, work.e, work.source, work.out]
                .into_iter()
                .flatten()
                .for_each(|buffer| free(d, buffer));
            d.destroy_buffer(self.weights.buffer.buffer, None);
            d.free_memory(self.weights.buffer.memory, None);
            self.pipelines
                .iter()
                .for_each(|&pipeline| d.destroy_pipeline(pipeline, None));
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_set_layout(self.set_layout, None);
            d.destroy_device(None);
        }
    }
}

/// The device, with exactly the features that the shaders use: the list here has
/// to be the one in `Features`, which `fit` checks.
fn create_device(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    family: u32,
) -> Result<ash::Device> {
    let priorities = [1.0];
    let queues = [vk::DeviceQueueCreateInfo::default()
        .queue_family_index(family)
        .queue_priorities(&priorities)];
    let mut v11 = vk::PhysicalDeviceVulkan11Features::default().storage_buffer16_bit_access(true);
    let mut v12 = vk::PhysicalDeviceVulkan12Features::default()
        .storage_buffer8_bit_access(true)
        .shader_float16(true)
        .shader_int8(true)
        .scalar_block_layout(true)
        .vulkan_memory_model(true);
    let mut v13 = vk::PhysicalDeviceVulkan13Features::default()
        .subgroup_size_control(true)
        .compute_full_subgroups(true);
    let mut matrix =
        vk::PhysicalDeviceCooperativeMatrixFeaturesKHR::default().cooperative_matrix(true);
    let mut features = vk::PhysicalDeviceFeatures2::default()
        .features(vk::PhysicalDeviceFeatures::default().shader_int16(true))
        .push_next(&mut v11)
        .push_next(&mut v12)
        .push_next(&mut v13)
        .push_next(&mut matrix);
    let extensions = [
        c"VK_KHR_cooperative_matrix".as_ptr(),
        c"VK_KHR_push_descriptor".as_ptr(),
    ];
    let info = vk::DeviceCreateInfo::default()
        .queue_create_infos(&queues)
        .enabled_extension_names(&extensions)
        .push_next(&mut features);
    // SAFETY: the infos live through the call.
    unsafe { instance.create_device(physical, &info, None) }
        .context("The graphics card could not be opened.")
}

/// The buffers of a run.
#[derive(Clone, Copy)]
struct Buffers {
    a: vk::Buffer,
    b: vk::Buffer,
    r: vk::Buffer,
    e: vk::Buffer,
    source: vk::Buffer,
    out: vk::Buffer,
}

/// One dispatch: the buffers at the bindings 0 to 3, and the workgroups.
struct Step {
    pipeline: vk::Pipeline,
    buffers: Vec<vk::DescriptorBufferInfo>,
    groups: [u32; 2],
}

/// What the processor's kernel makes of the tile when it is given the same
/// borders as the engine: the network in 32-bit numbers, so that only the
/// numbers differ. The program's own processor path has borders of its own. The
/// tests of the engine and the test of the card (`tuning`) use this.
pub fn judge<T: Sample>(
    net: &upscale_cpu::Network,
    frame: &Frame<'_, T>,
    tile: Rect,
    scale: Scale,
) -> Result<Vec<T>> {
    let borders = grown(tile, (frame.width, frame.height));
    let (width, height) = borders.grow(tile);
    let mut input = vec![0.0; 3 * width * height];
    planes(frame, tile, borders, three_mut(&mut input));
    let Some(output) = net.run(&input, (width, height), &|_| true) else {
        bail!("The processor stopped.");
    };
    let s = scale.factor();
    Ok(interleave(
        three(&output),
        width * s,
        s,
        tile,
        borders,
        frame.channels,
    ))
}

// ---------------------------------------------------------------------------
// One run: where the tile is, and what is sent
// ---------------------------------------------------------------------------

/// The pixels before and after a tile, in one direction. The whole frame has one
/// fixed area: `EDGE` before it and, after it, `EDGE` and what is missing to a
/// multiple of `block`. The area of every tile lies inside that one.
fn sides(start: usize, length: usize, frame: usize, block: usize) -> (usize, usize) {
    // Real pixels after the tile, and the room up to the end of the whole area.
    let rest = frame - start - length;
    let room_after = rest + (frame + 2 * EDGE).next_multiple_of(block) - frame - EDGE;
    let (mut before, mut after) = (PAD.min(start + EDGE), PAD.min(room_after));
    let missing = (before + length + after).next_multiple_of(block) - (before + length + after);
    let more = missing.min(room_after - after);
    after += more;
    // There is room: the whole area is a multiple of `block` too.
    before += missing - more;
    (before, after)
}

/// The borders of `tile`: 14 pixels of real neighbours where there are some, grown
/// until the tile with them is a multiple of 16 wide and of 8 high, which the
/// shaders need. What the network sees of the frame's edge must not depend on the
/// tile, or the edge of a video would flicker, as only the changed rectangle is
/// made again: so every tile's area lies inside the one area of the whole frame
/// (`sides`), and a tile at the edge sees what the whole frame sees there.
fn grown(tile: Rect, frame: (usize, usize)) -> Borders {
    let (left, right) = sides(tile.x, tile.width, frame.0, 16);
    let (top, bottom) = sides(tile.y, tile.height, frame.1, 8);
    Borders {
        left,
        right,
        top,
        bottom,
    }
}

/// The sizes of the buffers, in bytes.
struct Sizes {
    layer: u64,
    r: u64,
    e: u64,
}

/// Everything about one run that follows from the tile.
struct Job {
    push: [u32; PUSH_WORDS],
    /// The tile with its borders.
    width: usize,
    height: usize,
    tile: Rect,
    /// The part of the frame that is sent.
    part: Rect,
    frame_width: usize,
    step: usize,
    channels: usize,
    scale: usize,
    /// 8 or 16.
    bits: u32,
    source_bytes: u64,
    out_bytes: usize,
}

impl Job {
    fn new<T: Sample>(frame: &Frame<'_, T>, tile: Rect, scale: Scale) -> Result<Self> {
        let needed = (frame.width * frame.height).saturating_sub(1) * frame.step + frame.channels;
        let inside = tile.x + tile.width <= frame.width && tile.y + tile.height <= frame.height;
        if !matches!(frame.channels, 1 | 3)
            || frame.step < frame.channels
            || frame.samples.len() < needed
            || !inside
            || tile.pixels() == 0
            || !matches!(size_of::<T>(), 1 | 2)
        {
            bail!("The upscaler was given a picture of the wrong size.");
        }
        let borders = grown(tile, (frame.width, frame.height));
        let (width, height) = borders.grow(tile);
        // The part of the frame under the bordered tile: where the frame ends, the
        // shader repeats its outermost pixels.
        let (x0, y0) = (
            tile.x.saturating_sub(borders.left),
            tile.y.saturating_sub(borders.top),
        );
        let x1 = (tile.x + tile.width + borders.right).min(frame.width);
        let y1 = (tile.y + tile.height + borders.bottom).min(frame.height);
        let part = Rect {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        };
        let scale = scale.factor();
        let stride = width + 2;
        let words = [
            part.width,
            part.height,
            frame.step,
            frame.channels,
            tile.x - x0,
            tile.y - y0,
            borders.left,
            borders.top,
            width,
            height,
            tile.width,
            tile.height,
            stride,
            stride * (height + 2),
        ];
        let samples = part.width * part.height * frame.step;
        let out = tile.pixels() * scale * scale * frame.channels * size_of::<T>();
        Ok(Self {
            push: words.map(|word| word as u32),
            width,
            height,
            tile,
            part,
            frame_width: frame.width,
            step: frame.step,
            channels: frame.channels,
            scale,
            bits: 8 * size_of::<T>() as u32,
            source_bytes: (samples * size_of::<T>()).next_multiple_of(4) as u64,
            out_bytes: out,
        })
    }

    fn sizes(&self) -> Sizes {
        // The last layer writes 16 (2x) or 48 (4x) numbers for every pixel.
        let numbers = if self.scale == 2 { 16 } else { 48 };
        let pixels = (self.width * self.height) as u64;
        Sizes {
            // 64 channels of 2 bytes, and the ring of zeros.
            layer: 128 * (self.width as u64 + 2) * (self.height as u64 + 2),
            r: pixels * numbers * 2,
            e: pixels * 16,
        }
    }

    /// Copies the part of the frame that is sent to `to`, a row after the other.
    ///
    /// # Safety
    /// `to` is valid for `source_bytes`.
    unsafe fn copy_source<T: Sample>(&self, frame: &Frame<'_, T>, to: *mut u8) {
        let bytes = size_of::<T>();
        // SAFETY: the samples are plain whole numbers.
        let from = unsafe {
            std::slice::from_raw_parts(
                frame.samples.as_ptr().cast::<u8>(),
                size_of_val(frame.samples),
            )
        };
        let row = self.part.width * self.step * bytes;
        // The last pixel of a row has no use for the samples after its colors.
        let used = ((self.part.width - 1) * self.step + self.channels) * bytes;
        // SAFETY: as the caller says; the padding after the rows is left alone.
        let to = unsafe { std::slice::from_raw_parts_mut(to, row * self.part.height) };
        to.par_chunks_mut(row).enumerate().for_each(|(y, line)| {
            let start = ((self.part.y + y) * self.frame_width + self.part.x) * self.step * bytes;
            line[..used].copy_from_slice(&from[start..start + used]);
        });
    }
}

/// `count` samples from the mapped result, copied by all the threads, 1 MB at a
/// time. The vector is not cleared first.
///
/// # Safety
/// `from` is valid for `count` samples, and every bit pattern is a sample.
unsafe fn read_samples<T: Sample>(from: *const u8, count: usize) -> Vec<T> {
    let mut samples: Vec<T> = Vec::with_capacity(count);
    let from = from as usize;
    let piece = (1 << 20) / size_of::<T>();
    samples.spare_capacity_mut()[..count]
        .par_chunks_mut(piece)
        .enumerate()
        .for_each(|(number, part)| {
            let source = (from as *const T).wrapping_add(number * piece);
            // SAFETY: as the caller says; the parts do not overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(source, part.as_mut_ptr().cast::<T>(), part.len())
            };
        });
    // SAFETY: all `count` samples were written.
    unsafe { samples.set_len(count) };
    samples
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upscale::{Hooks, Upscaler, testing};

    fn rect(x: usize, y: usize, width: usize, height: usize) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn frame<T>(
        samples: &[T],
        width: usize,
        height: usize,
        step: usize,
        channels: usize,
    ) -> Frame<'_, T> {
        Frame {
            samples,
            width,
            height,
            step,
            channels,
        }
    }
    use std::sync::MutexGuard;

    // -----------------------------------------------------------------------
    // What a card must be able to do, with cards that nobody here owns
    // -----------------------------------------------------------------------

    fn shape(m: u32, n: u32, k: u32, sums: vk::ComponentTypeKHR) -> Shape {
        Shape {
            m,
            n,
            k,
            a: vk::ComponentTypeKHR::FLOAT16,
            b: vk::ComponentTypeKHR::FLOAT16,
            c: sums,
            result: sums,
            scope: vk::ScopeKHR::SUBGROUP,
            saturating: false,
        }
    }

    /// The shapes of 16 x 16 x 16 with sums of both kinds, and others.
    fn shapes(list: &[(u32, u32, u32)], both_sums: bool) -> Vec<Shape> {
        let mut shapes = Vec::new();
        for &(m, n, k) in list {
            shapes.push(shape(m, n, k, vk::ComponentTypeKHR::FLOAT32));
            if both_sums {
                shapes.push(shape(m, n, k, vk::ComponentTypeKHR::FLOAT16));
            }
        }
        shapes
    }

    /// The RTX 3060 as it is here.
    fn rtx_3060() -> Abilities {
        Abilities {
            api: vk::make_api_version(0, 1, 4, 0),
            vendor: NVIDIA,
            driver: Driver::Nvidia,
            software: false,
            matrix_extension: true,
            push_descriptor: true,
            features: Features {
                cooperative_matrix: true,
                storage_16: true,
                storage_8: true,
                float16: true,
                int8: true,
                int16: true,
                scalar_layout: true,
                memory_model: true,
                subgroup_size_control: true,
                full_subgroups: true,
            },
            matrix_in_compute: true,
            subgroup: (32, 32),
            can_require_subgroup: true,
            shapes: shapes(&[(16, 16, 16), (16, 8, 16), (16, 8, 8)], true),
            shared_memory: 48 << 10,
            invocations: 1024,
            buffer_range: u64::from(u32::MAX),
        }
    }

    fn radv_rdna3() -> Abilities {
        Abilities {
            vendor: AMD,
            driver: Driver::Radv,
            subgroup: (32, 64),
            shapes: shapes(&[(16, 16, 16)], true),
            shared_memory: 64 << 10,
            ..rtx_3060()
        }
    }

    #[test]
    fn the_cards_that_fit_and_the_ones_that_do_not() {
        let plan = |rows, require_subgroup| {
            Ok(Plan {
                rows,
                require_subgroup,
            })
        };
        assert_eq!(fit(&rtx_3060()), plan(8, true));
        // AMD's compiler spills with 8 rows.
        assert_eq!(fit(&radv_rdna3()), plan(4, true));
        // NVK cannot be asked for a subgroup size, and has only the one.
        let nvk_ampere = Abilities {
            driver: Driver::Nvk,
            can_require_subgroup: false,
            ..rtx_3060()
        };
        assert_eq!(fit(&nvk_ampere), plan(8, false));

        let gtx_1660 = Abilities {
            matrix_extension: false,
            features: Features {
                cooperative_matrix: false,
                ..rtx_3060().features
            },
            shapes: Vec::new(),
            ..rtx_3060()
        };
        assert_eq!(fit(&gtx_1660), Err("VK_KHR_cooperative_matrix"));
        // The extension and the shapes are not enough: the feature bit decides.
        let nvk_turing = Abilities {
            driver: Driver::Nvk,
            features: Features {
                cooperative_matrix: false,
                ..rtx_3060().features
            },
            ..rtx_3060()
        };
        assert_eq!(fit(&nvk_turing), Err("cooperativeMatrix"));
        let radv_rdna2 = Abilities {
            features: Features {
                cooperative_matrix: false,
                ..rtx_3060().features
            },
            ..radv_rdna3()
        };
        assert_eq!(fit(&radv_rdna2), Err("cooperativeMatrix"));
        let amdvlk = Abilities {
            driver: Driver::Amdvlk,
            ..radv_rdna3()
        };
        assert!(fit(&amdvlk).is_err());
        // Intel's matrices are other ones: Arc A with sums of 32 bits only, Arc B.
        let arc_a = Abilities {
            vendor: 0x8086,
            driver: Driver::IntelMesa,
            subgroup: (8, 32),
            shapes: shapes(&[(8, 8, 16)], false),
            ..rtx_3060()
        };
        let arc_b = Abilities {
            shapes: shapes(&[(8, 16, 16)], true),
            ..arc_a.clone()
        };
        assert_eq!(fit(&arc_a), Err("16x16x16 matrices of 16-bit floats"));
        assert_eq!(fit(&arc_b), Err("16x16x16 matrices of 16-bit floats"));
        let lavapipe = Abilities {
            driver: Driver::Llvmpipe,
            software: true,
            subgroup: (8, 8),
            shapes: shapes(&[(8, 8, 8)], true),
            ..rtx_3060()
        };
        assert!(fit(&lavapipe).is_err());
    }

    #[test]
    fn each_thing_that_is_missing_is_named() {
        const SHAPES: &str = "16x16x16 matrices of 16-bit floats";
        let broken = |change: fn(&mut Abilities)| {
            let mut card = rtx_3060();
            change(&mut card);
            fit(&card)
        };
        assert_eq!(broken(|c| c.api = vk::API_VERSION_1_2), Err("Vulkan 1.3"));
        assert_eq!(
            broken(|c| c.push_descriptor = false),
            Err("VK_KHR_push_descriptor")
        );
        assert_eq!(
            broken(|c| c.features.storage_8 = false),
            Err("storageBuffer8BitAccess")
        );
        assert_eq!(
            broken(|c| c.features.memory_model = false),
            Err("vulkanMemoryModel")
        );
        assert_eq!(
            broken(|c| c.features.full_subgroups = false),
            Err("computeFullSubgroups")
        );
        assert_eq!(
            broken(|c| c.matrix_in_compute = false),
            Err("matrices in compute shaders")
        );
        assert_eq!(broken(|c| c.subgroup = (16, 16)), Err("subgroups of 32"));
        assert_eq!(
            broken(|c| c.subgroup = (32, 64)),
            Ok(Plan {
                rows: 8,
                require_subgroup: true
            })
        );
        assert_eq!(
            broken(|c| {
                c.subgroup = (32, 64);
                c.can_require_subgroup = false;
            }),
            Err("subgroups of 32")
        );
        assert_eq!(
            broken(|c| c.shapes.retain(|s| s.c != vk::ComponentTypeKHR::FLOAT16)),
            Err(SHAPES)
        );
        assert_eq!(
            broken(|c| c.shapes.iter_mut().for_each(|s| s.saturating = true)),
            Err(SHAPES)
        );
        assert_eq!(
            broken(|c| c
                .shapes
                .iter_mut()
                .for_each(|s| s.scope = vk::ScopeKHR::WORKGROUP)),
            Err(SHAPES)
        );
        assert_eq!(
            broken(|c| c.shared_memory = 16 << 10),
            Err("32 KB of shared memory")
        );
        assert_eq!(
            broken(|c| c.invocations = 128),
            Err("256 invocations in a workgroup")
        );
        assert_eq!(
            broken(|c| c.buffer_range = 128 << 20),
            Err("buffers of 1 GB")
        );
    }

    #[test]
    fn the_queue_is_the_one_with_graphics_and_compute() {
        let family = |flags| vk::QueueFamilyProperties::default().queue_flags(flags);
        let compute = vk::QueueFlags::COMPUTE | vk::QueueFlags::TRANSFER;
        let both = compute | vk::QueueFlags::GRAPHICS;
        assert_eq!(queue_family(&[family(both), family(compute)]), Some(0));
        // NVIDIA's compute-only family stalled.
        assert_eq!(queue_family(&[family(compute), family(both)]), Some(1));
        assert_eq!(
            queue_family(&[family(vk::QueueFlags::TRANSFER), family(compute)]),
            Some(1)
        );
        assert_eq!(queue_family(&[family(vk::QueueFlags::TRANSFER)]), None);
    }

    // -----------------------------------------------------------------------
    // The shaders, the cache file, the numbers, the geometry
    // -----------------------------------------------------------------------

    #[test]
    fn the_shaders_are_compiled_from_the_sources() {
        let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/shaders");
        let checked = std::process::Command::new("sha256sum")
            .args(["--check", "--status", "spirv/sources.sha256"])
            .current_dir(folder)
            .status()
            .expect("sha256sum is needed to check the shaders");
        assert!(
            checked.success(),
            "a shader changed: run assets/shaders/build.sh"
        );
    }

    #[test]
    fn the_version_follows_the_shaders() {
        let version = version();
        assert_eq!(version.len(), 16);
        assert!(version.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(version, self::version());
    }

    fn properties(vendor: u32, device: u32, uuid: u8) -> vk::PhysicalDeviceProperties {
        vk::PhysicalDeviceProperties {
            vendor_id: vendor,
            device_id: device,
            pipeline_cache_uuid: [uuid; 16],
            ..Default::default()
        }
    }

    /// What a driver's cache starts with: the header of Vulkan, then its data.
    fn driver_cache(p: &vk::PhysicalDeviceProperties) -> Vec<u8> {
        let mut data = Vec::new();
        for word in [32, 1, p.vendor_id, p.device_id] {
            data.extend_from_slice(&u32::to_le_bytes(word));
        }
        data.extend_from_slice(&p.pipeline_cache_uuid);
        data.extend((0..500).map(|i| (i * 7) as u8));
        data
    }

    fn scratch(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("vulkan-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn the_cache_file_is_only_taken_back_whole_and_for_the_same_card() {
        let folder = scratch("cache");
        let path = folder.join("a").join("cache.bin");
        let card = properties(0x10de, 0x2504, 1);
        let data = driver_cache(&card);
        assert!(load_cache(&path, &card).is_empty(), "no file");
        // The folder is made, as it may not be there on the first run.
        save_cache(&path, data.clone()).unwrap();
        assert_eq!(load_cache(&path, &card), data);
        // Another card, another driver (the uuid), or nothing like a cache.
        assert!(load_cache(&path, &properties(0x10de, 0x2505, 1)).is_empty());
        assert!(load_cache(&path, &properties(0x1002, 0x2504, 1)).is_empty());
        assert!(load_cache(&path, &properties(0x10de, 0x2504, 2)).is_empty());
        // A flipped bit anywhere, in the driver's header or after it.
        let file = std::fs::read(&path).unwrap();
        for at in [0, 9, 20, 100, file.len() - 1] {
            let mut flipped = file.clone();
            flipped[at] ^= 0x10;
            std::fs::write(&path, &flipped).unwrap();
            assert!(load_cache(&path, &card).is_empty(), "bit at {at}");
        }
        // A file that was cut, and one that is too short to have a header.
        for length in [file.len() - 1, file.len() / 2, 39, 8, 0] {
            std::fs::write(&path, &file[..length]).unwrap();
            assert!(load_cache(&path, &card).is_empty(), "length {length}");
        }
        // Writing leaves nothing beside it, and a folder that cannot be made is no error to the engine.
        std::fs::write(&path, &file).unwrap();
        save_cache(&path, data.clone()).unwrap();
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        assert!(save_cache(&path.join("below a file"), data).is_err());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_cache_file_is_not_made_in_tests() {
        assert_eq!(cache_path(&properties(0x10de, 0x2504, 1)), None);
    }

    #[test]
    fn weights_are_laid_out_for_the_matrices() {
        let layers = model::layers(Scale::Two).unwrap();
        // c0: the output is the row, the input (tap * 3 + color) the column.
        let first = first_matrices(&layers[0]);
        assert_eq!(first.len(), 2 * 4 * 256);
        // Output 20, tap 5, color 1 is input 16: chunk 1, column 0; output block 1, row 4.
        assert_eq!(
            first[(4 + 1) * 256 + 4 * 16],
            layers[0].kernels[(20 * 3 + 1) * 9 + 5]
        );
        // The columns after the 27 are zero.
        assert_eq!(first[(4 + 1) * 256 + 4 * 16 + 12], 0.0);
        // A middle layer: [tap][input block][output block], the input is the row.
        let middle = conv_matrices(&layers[3]);
        assert_eq!(middle.len(), 9 * 4 * 4 * 256);
        // Tap 7, input 35 (block 2, row 3), output 50 (block 3, column 2).
        let at = ((7 * 4 + 2) * 4 + 3) * 256 + 3 * 16 + 2;
        assert_eq!(middle[at], layers[3].kernels[(50 * 64 + 35) * 9 + 7]);
        // The last layer of 2x: 12 outputs, padded to one block.
        let last = conv_matrices(&layers[17]);
        assert_eq!(last.len(), 9 * 4 * 256);
        assert_eq!(rest(&layers[17]).len(), 16);
        assert_eq!(rest(&layers[17])[12..], [0.0; 4]);
        assert_eq!(rest(&layers[3]).len(), 128);
        assert_eq!(rest(&layers[3])[64], layers[3].slopes[0]);
        let four = model::layers(Scale::Four).unwrap();
        assert_eq!(conv_matrices(&four[17]).len(), 9 * 4 * 3 * 256);
        assert_eq!(rest(&four[17]).len(), 48);
        // Every part of the blob starts at a multiple of 256 bytes.
        let mut blob = Blob::default();
        let spans = [blob.add(&[1.0; 3]), blob.add(&[2.0; 200]), blob.add(&[3.0])];
        assert!(spans.iter().all(|span| span.offset % 256 == 0));
        assert_eq!(spans[1].offset, 256);
        assert_eq!(spans[1].size, 400);
        assert_eq!(blob.0[spans[2].offset as usize..][..2], [0x00, 0x42]);
    }

    #[test]
    fn borders_grow_to_the_blocks_of_the_shaders() {
        let frame = (100, 80);
        // The whole frame: 6 on each side, 112 wide and 92 high, so 4 more below.
        let whole = grown(rect(0, 0, 100, 80), frame);
        assert_eq!(
            whole,
            Borders {
                left: 6,
                right: 6,
                top: 6,
                bottom: 10
            }
        );
        // In the middle: 14 on each side, 128 and 64, nothing to add, and with
        // another size, 12 and 4 more.
        let middle = grown(rect(30, 20, 100, 36), (200, 150));
        assert_eq!(
            middle,
            Borders {
                left: 14,
                right: 14,
                top: 14,
                bottom: 14
            }
        );
        let more = grown(rect(30, 20, 72, 32), (200, 150));
        assert_eq!(
            more,
            Borders {
                left: 14,
                right: 26,
                top: 14,
                bottom: 18
            }
        );
        // At the right and bottom edge of the frame the tile gets what is left of the
        // whole frame's area: repeated pixels, and at the bottom the rest to the
        // block goes to the top, where there are real neighbours.
        let corner = grown(rect(136, 86, 64, 64), (200, 150));
        assert_eq!(
            corner,
            Borders {
                left: 14,
                right: 18,
                top: 20,
                bottom: 12
            }
        );
        // However the tile is, the size is a multiple of the blocks.
        for width in 1..40 {
            for height in 1..20 {
                let (w, h) =
                    grown(rect(5, 3, width, height), (300, 300)).grow(rect(5, 3, width, height));
                assert_eq!((w % 16, h % 8), (0, 0));
            }
        }
    }

    #[test]
    fn every_tiles_area_lies_inside_the_one_of_the_whole_frame() {
        let sizes = [
            (1, 1),
            (5, 3),
            (15, 7),
            (16, 8),
            (17, 9),
            (47, 33),
            (100, 80),
        ];
        for (width, height) in sizes {
            for (frame, block) in [(width, 16), (height, 8)] {
                // The whole frame's area: EDGE before it, EDGE and the rest to the
                // block after it.
                let end = (frame + 2 * EDGE).next_multiple_of(block) - EDGE;
                assert_eq!(sides(0, frame, frame, block), (EDGE, end - frame));
                for start in 0..frame {
                    for length in 1..=frame - start {
                        let (before, after) = sides(start, length, frame, block);
                        let what = format!("{start} + {length} of {frame}: {before} {after}");
                        assert_eq!((before + length + after) % block, 0, "{what}");
                        assert!(before <= start + EDGE, "{what}");
                        assert!(start + length + after <= end, "{what}");
                        // At least what a tile needs, or all that there is.
                        assert!(before >= PAD.min(start + EDGE), "{what}");
                        assert!(after >= PAD.min(end - start - length), "{what}");
                    }
                }
            }
        }
    }

    #[test]
    fn what_is_sent_is_the_part_of_the_frame_under_the_bordered_tile() {
        let samples = vec![0_u8; 200 * 150 * 4];
        let frame = frame(&samples, 200, 150, 4, 3);
        // In the middle: 14 round, which is 72 + 28 = 100 wide and 60 high, and
        // grown to 112 and 64 with real neighbours.
        let job = Job::new(&frame, rect(50, 40, 72, 32), Scale::Two).unwrap();
        assert_eq!(job.part, rect(36, 26, 112, 64));
        assert_eq!((job.width, job.height), (112, 64));
        // The tile's place in what is sent, and its borders.
        assert_eq!(
            &job.push[..12],
            &[112, 64, 4, 3, 14, 14, 14, 14, 112, 64, 72, 32]
        );
        assert_eq!(&job.push[12..], &[114, 114 * 66]);
        assert_eq!(
            (job.source_bytes, job.out_bytes),
            (112 * 64 * 4, 72 * 32 * 4 * 3)
        );
        // At the left and top edge the border is repeated pixels: nothing is sent
        // for it, and the tile is at the start of what is sent.
        let job = Job::new(&frame, rect(0, 0, 64, 64), Scale::Four).unwrap();
        assert_eq!(job.part, rect(0, 0, 90, 82));
        assert_eq!(&job.push[4..8], &[0, 0, 6, 6]);
        assert_eq!((job.width, job.height), (96, 88));
        // At the right and bottom edge the grown part has nothing to send either.
        let job = Job::new(&frame, rect(136, 86, 64, 64), Scale::Two).unwrap();
        assert_eq!(job.part, rect(122, 66, 78, 84));
        assert_eq!(&job.push[4..8], &[14, 20, 14, 20]);
        assert_eq!((job.width, job.height), (96, 96));
        // A tile that is not in the frame, or a frame that is too short.
        assert!(Job::new(&frame, rect(150, 0, 64, 64), Scale::Two).is_err());
        assert!(Job::new(&frame, rect(0, 0, 0, 64), Scale::Two).is_err());
        let short = Frame {
            samples: &samples[..200 * 150 * 4 - 4],
            ..frame
        };
        assert!(Job::new(&short, rect(0, 0, 10, 10), Scale::Two).is_err());
    }

    // -----------------------------------------------------------------------
    // The engine on a card
    // -----------------------------------------------------------------------

    /// The engine, and the processor's kernel that judges it. Tests take turns
    /// with the card.
    struct Setup {
        _turn: MutexGuard<'static, ()>,
        net: upscale_cpu::Network,
        engine: Engine,
    }

    /// The engine on the first card that runs it, `None` where there is none.
    fn setup(scale: Scale) -> Option<Setup> {
        let (turn, vulkan, gpu) = card()?;
        let engine = Engine::load(&vulkan, &gpu, scale).unwrap();
        Some(Setup {
            _turn: turn,
            net: upscale_cpu::load(scale).unwrap(),
            engine,
        })
    }

    /// Noise and hard edges, as `tuning::picture`: `channels` colors and `step`
    /// samples to a pixel.
    fn picture<T: Sample>(width: usize, height: usize, step: usize, channels: usize) -> Vec<T> {
        let mut state = 7_u32;
        let mut samples = Vec::with_capacity(width * height * step);
        for y in 0..height {
            for x in 0..width {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (state >> 28) as f32;
                let edge = if (x / 97 + y / 97) % 2 == 0 {
                    0.0
                } else {
                    60.0
                };
                let places = [(x, width), (y, height), (x + y, width + height)];
                for (position, span) in places.into_iter().take(channels) {
                    let value = (position * 150 / span) as f32 + edge + noise + 20.0;
                    samples.push(T::from_unit(value.clamp(0.0, 255.0) / 255.0));
                }
                // The alpha, which the network never sees.
                samples.extend((channels..step).map(|_| T::from_unit(0.37)));
            }
        }
        samples
    }

    /// The largest and the mean difference, in 255ths of the range.
    fn difference<T: Sample>(got: &[T], want: &[T]) -> (f32, f32) {
        assert_eq!(got.len(), want.len());
        let (mut largest, mut sum) = (0.0_f32, 0.0_f64);
        for (a, b) in got.iter().zip(want) {
            let d = 255.0 * (a.to_unit() - b.to_unit()).abs();
            largest = largest.max(d);
            sum += f64::from(d);
        }
        (largest, (sum / got.len().max(1) as f64) as f32)
    }

    /// The engine against the processor's kernel, on a whole picture.
    fn agrees<T: Sample>(
        setup: &Setup,
        (width, height): (usize, usize),
        step: usize,
        channels: usize,
    ) {
        let samples = picture::<T>(width, height, step, channels);
        let frame = frame(&samples, width, height, step, channels);
        let tile = Rect::whole(width, height);
        let got = setup.engine.run(&frame, tile).unwrap();
        let (largest, mean) = difference(
            &got,
            &judge(&setup.net, &frame, tile, setup.engine.scale).unwrap(),
        );
        let what = format!(
            "{width}x{height}, {channels} of {step}, {} bits: {largest} {mean}",
            8 * size_of::<T>()
        );
        // The sums of the middle layers are 16-bit numbers, which costs some of
        // the exactness, more at 4x. ncnn's matrix setting has a mean of 0.07 and
        // 0.27 and a largest of 1 and 4 on the same picture (measured).
        let (most, mean_limit) = if setup.engine.scale == Scale::Two {
            (2.0, 0.15)
        } else {
            (3.0, 0.2)
        };
        assert!(largest.round() <= most && mean < mean_limit, "{what}");
    }

    const SIZES: [(usize, usize); 6] = [(1, 1), (5, 3), (16, 8), (17, 9), (250, 131), (640, 360)];

    #[test]
    fn the_engine_does_what_the_processor_does() {
        for scale in [Scale::Two, Scale::Four] {
            let Some(setup) = setup(scale) else { return };
            for size in SIZES {
                agrees::<u8>(&setup, size, 3, 3);
                agrees::<u16>(&setup, size, 3, 3);
            }
        }
    }

    #[test]
    fn gray_and_color_with_alpha_do_the_same() {
        for scale in [Scale::Two, Scale::Four] {
            let Some(setup) = setup(scale) else { return };
            for size in [(5, 3), (17, 9), (250, 131)] {
                agrees::<u8>(&setup, size, 1, 1);
                agrees::<u16>(&setup, size, 1, 1);
                agrees::<u8>(&setup, size, 4, 3);
                agrees::<u16>(&setup, size, 4, 3);
            }
        }
    }

    #[test]
    fn away_from_the_edges_it_is_the_plain_network() {
        // The program's processor path has other borders than the engine, which
        // shows near the edge of the frame, as far as the network sees: 18 pixels.
        for scale in [Scale::Two, Scale::Four] {
            let Some(setup) = setup(scale) else { return };
            let cpu = Upscaler::on_cpu(scale).unwrap();
            let (width, height, s) = (200, 120, scale.factor());
            let samples = picture::<u8>(width, height, 3, 3);
            let frame = frame(&samples, width, height, 3, 3);
            let tile = Rect::whole(width, height);
            let hooks = Hooks {
                progress: &|_| {},
                cancelled: &|| false,
            };
            let want = cpu.upscale_rect(&frame, tile, hooks).unwrap();
            let got = setup.engine.run(&frame, tile).unwrap();
            let margin = 20 * s;
            let inside = |picture: &[u8]| -> Vec<u8> {
                (margin..height * s - margin)
                    .flat_map(|y| {
                        picture
                            [(y * width * s + margin) * 3..(y * width * s + width * s - margin) * 3]
                            .to_vec()
                    })
                    .collect()
            };
            let (largest, mean) = difference(&inside(&got), &inside(&want));
            assert!(
                largest.round() <= 2.0 && mean < 0.2,
                "{s}x: {largest} {mean}"
            );
        }
    }

    #[test]
    fn a_tile_is_what_the_whole_frame_has_there() {
        let Some(setup) = setup(Scale::Two) else {
            return;
        };
        let (width, height) = (200, 150);
        let samples = picture::<u8>(width, height, 3, 3);
        let frame = frame(&samples, width, height, 3, 3);
        let whole = setup
            .engine
            .run(&frame, Rect::whole(width, height))
            .unwrap();
        // The middle, the four edges and the four corners, and a narrow one.
        let tiles = [
            rect(60, 50, 80, 50),
            rect(70, 0, 50, 40),
            rect(70, 110, 50, 40),
            rect(0, 50, 40, 50),
            rect(160, 50, 40, 50),
            rect(0, 0, 40, 40),
            rect(160, 0, 40, 40),
            rect(0, 110, 40, 40),
            rect(160, 110, 40, 40),
            rect(99, 3, 1, 70),
            // Odd sizes that end at the right and bottom edge, and 5 pixels before it.
            rect(200 - 37, 20, 37, 50),
            rect(200 - 41, 20, 41, 50),
            rect(200 - 50, 20, 50, 50),
            rect(195 - 37, 20, 37, 50),
            rect(195 - 41, 20, 41, 50),
            rect(195 - 50, 20, 50, 50),
            rect(20, 150 - 37, 50, 37),
            rect(20, 150 - 41, 50, 41),
            rect(20, 145 - 41, 50, 41),
            rect(20, 145 - 50, 50, 50),
            rect(200 - 37, 150 - 41, 37, 41),
            rect(195 - 41, 145 - 37, 41, 37),
            rect(200 - 50, 150 - 50, 50, 50),
        ];
        for rect in tiles {
            let got = setup.engine.run(&frame, rect).unwrap();
            let (mut inside, mut near) = (0.0_f32, 0.0_f32);
            for y in 0..rect.height * 2 {
                for x in 0..rect.width * 2 {
                    let (fx, fy) = (rect.x * 2 + x, rect.y * 2 + y);
                    let at = (fy * width * 2 + fx) * 3;
                    let own = (y * rect.width * 2 + x) * 3;
                    let (a, b) = (&got[own..own + 3], &whole[at..at + 3]);
                    let d = difference(a, b).0;
                    // Near the frame's edge, within the network's reach (18 pixels),
                    // the tile must see what the whole frame sees there.
                    let reach = 18 * 2;
                    let edge = fx < reach
                        || fy < reach
                        || fx + reach >= width * 2
                        || fy + reach >= height * 2;
                    if edge {
                        near = near.max(d)
                    } else {
                        inside = inside.max(d)
                    }
                }
            }
            // Mostly 1; a pixel of this noise is 2 now and then (measured).
            assert!(inside.round() <= 2.0, "{rect:?}: {inside}");
            assert!(near.round() <= 2.0, "{rect:?} at the edge: {near}");
        }
    }

    #[test]
    fn the_size_of_the_last_run_leaves_nothing_behind() {
        let Some(setup) = setup(Scale::Four) else {
            return;
        };
        let make = |width, height| picture::<u8>(width, height, 3, 3);
        let (large, small) = (make(190, 120), make(23, 17));
        let run = |samples: &[u8], width, height| {
            let frame = Frame {
                samples,
                width,
                height,
                step: 3,
                channels: 3,
            };
            setup
                .engine
                .run(&frame, Rect::whole(width, height))
                .unwrap()
        };
        // The ring of zeros moves with the size, and the buffers keep what was in them.
        let first = run(&large, 190, 120);
        let _ = run(&small, 23, 17);
        assert!(first == run(&large, 190, 120));
        assert!(first == run(&large, 190, 120));
    }

    #[test]
    fn two_threads_at_once_get_the_right_pictures() {
        let Some(setup) = setup(Scale::Two) else {
            return;
        };
        let (a, b) = (picture::<u8>(120, 90, 3, 3), picture::<u16>(77, 140, 4, 3));
        let frame_a = frame(&a, 120, 90, 3, 3);
        let frame_b = frame(&b, 77, 140, 4, 3);
        let (tile_a, tile_b) = (Rect::whole(120, 90), Rect::whole(77, 140));
        let scale = setup.engine.scale;
        let (want_a, want_b) = (
            judge(&setup.net, &frame_a, tile_a, scale).unwrap(),
            judge(&setup.net, &frame_b, tile_b, scale).unwrap(),
        );
        std::thread::scope(|scope| {
            let engine = &setup.engine;
            let one = scope.spawn(|| {
                (0..12)
                    .map(|_| engine.run(&frame_a, tile_a).unwrap())
                    .collect::<Vec<_>>()
            });
            let other = scope.spawn(|| {
                (0..12)
                    .map(|_| engine.run(&frame_b, tile_b).unwrap())
                    .collect::<Vec<_>>()
            });
            for got in one.join().unwrap() {
                assert!(difference(&got, &want_a).0.round() <= 2.0);
            }
            for got in other.join().unwrap() {
                assert!(difference(&got, &want_b).0.round() <= 2.0);
            }
        });
    }

    #[test]
    fn a_tile_that_does_not_fit_is_an_error_and_the_engine_goes_on() {
        let Some(setup) = setup(Scale::Two) else {
            return;
        };
        let samples = picture::<u8>(40, 30, 3, 3);
        let small = frame(&samples, 40, 30, 3, 3);
        let ok = setup.engine.run(&small, Rect::whole(40, 30)).unwrap();
        // More than the card has: a huge frame that is never filled in.
        let side = 20_000;
        let huge = vec![0_u8; side * side * 3];
        let frame_huge = frame(&huge, side, side, 3, 3);
        assert!(
            setup
                .engine
                .run(&frame_huge, Rect::whole(side, side))
                .is_err()
        );
        // Wrong sizes are no reason to fail later runs, and the result is the same.
        assert!(setup.engine.run(&small, rect(30, 0, 20, 5)).is_err());
        assert!(setup.engine.run(&small, Rect::whole(40, 30)).unwrap() == ok);
    }

    #[test]
    fn the_cache_file_is_written_by_the_first_load_and_used_by_the_second() {
        let Some((_turn, vulkan, gpu)) = card() else {
            return;
        };
        let folder = scratch("engine-cache");
        let path = folder.join("pipelines.bin");
        for _ in 0..2 {
            let engine = Engine::load_with(&vulkan, &gpu, Scale::Two, Some(&path)).unwrap();
            drop(engine);
        }
        let card = vulkan.find(&gpu).unwrap();
        // A driver that has nothing to save leaves no file.
        if path.exists() {
            assert!(!load_cache(&path, &card.properties).is_empty());
        }
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_cards_are_listed_with_what_they_can_do() {
        let Some((_turn, vulkan, gpu)) = card() else {
            return;
        };
        assert!(vulkan.cards().len() >= vulkan.usable().len());
        assert!(gpu.engine && gpu.matrix && gpu.half);
        assert_eq!(vulkan.cards()[gpu.index as usize].name, gpu.name);
        let with = vulkan.with_memory(&gpu);
        assert!(with.memory > 0);
        assert_eq!(with.name, gpu.name);
        // A card that is not in the list is not found.
        assert!(
            vulkan
                .find(&Gpu {
                    name: "nothing".into(),
                    ..gpu
                })
                .is_none()
        );
    }

    /// The first card that runs the engine, with the turn.
    fn card() -> Option<(MutexGuard<'static, ()>, Arc<Vulkan>, Gpu)> {
        let turn = testing::turn();
        let vulkan = Vulkan::start().ok()?;
        let gpu = vulkan.usable().into_iter().find(|gpu| gpu.engine)?;
        Some((turn, vulkan, gpu))
    }

    /// Prints the nanoseconds a pixel takes: `cargo test bench_engine --
    /// --ignored --nocapture`, on its own, through `card.sh`.
    #[test]
    #[ignore = "measures"]
    fn bench_engine() {
        for scale in [Scale::Two, Scale::Four] {
            let Some(setup) = setup(scale) else { return };
            for (width, height) in [(1920, 1080), (640, 360)] {
                bench::<u8>(&setup, width, height);
                bench::<u16>(&setup, width, height);
            }
        }
    }

    fn bench<T: Sample>(setup: &Setup, width: usize, height: usize) {
        let samples = picture::<T>(width, height, 3, 3);
        let frame = frame(&samples, width, height, 3, 3);
        let tile = Rect::whole(width, height);
        // The card clocks up in the first 0.4 s.
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(400) {
            setup.engine.run(&frame, tile).unwrap();
        }
        let mut times: Vec<f64> = (0..30)
            .map(|_| {
                setup
                    .engine
                    .run_timed(&frame, tile)
                    .unwrap()
                    .1
                    .as_secs_f64()
                    * 1e9
                    / (width * height) as f64
            })
            .collect();
        times.sort_by(f64::total_cmp);
        println!(
            "{}x {width}x{height} {} bits: best {:.1} ns, median {:.1} ns per pixel",
            setup.engine.scale.factor(),
            8 * size_of::<T>(),
            times[0],
            times[15]
        );
    }

    #[test]
    #[ignore = "measures"]
    fn bench_load() {
        // CACHE: a file for our pipeline cache (none: the driver's own only).
        let cache = std::env::var_os("CACHE").map(PathBuf::from);
        let Some((_turn, vulkan, gpu)) = card() else {
            return;
        };
        let start = Instant::now();
        let engine = Engine::load_with(&vulkan, &gpu, Scale::Two, cache.as_deref()).unwrap();
        println!("load: {:.0} ms", start.elapsed().as_secs_f64() * 1e3);
        drop(engine);
    }

    /// ncnn's matrix setting on the same picture, for the ratio: the nanoseconds a
    /// pixel of the frame takes, best and median, as the engine's bench prints.
    #[test]
    #[ignore = "measures"]
    fn bench_ncnn() {
        use crate::ncnn::{self, Settings};
        let Some((_turn, _vulkan, gpu)) = card() else {
            return;
        };
        for (scale, settings) in [
            (Scale::Two, Settings::SAFE),
            (Scale::Two, Settings::MATRIX),
            (Scale::Four, Settings::SAFE),
            (Scale::Four, Settings::MATRIX),
        ] {
            let net = ncnn::Net::load(scale, gpu.clone(), settings).unwrap();
            // The tile as the program gives it: with 14 pixels of border.
            let (width, height) = (1920 + 28, 1080 + 28);
            let mut input = net.input(width, height).unwrap();
            for (number, plane) in input.planes().into_iter().enumerate() {
                plane
                    .iter_mut()
                    .enumerate()
                    .for_each(|(i, v)| *v = ((i * (number + 3)) % 251) as f32 / 251.0);
            }
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(400) {
                net.run(&input).unwrap();
            }
            let mut times: Vec<f64> = (0..30)
                .map(|_| {
                    net.run_timed(&input).unwrap().1.as_secs_f64() * 1e9 / (1920 * 1080) as f64
                })
                .collect();
            times.sort_by(f64::total_cmp);
            println!(
                "ncnn {} {}x 1920x1080: best {:.1} ns, median {:.1} ns per pixel",
                settings.name(),
                scale.factor(),
                times[0],
                times[15]
            );
        }
    }

    /// The driver bug behind `31=1` made ncnn draw stripes now and then: the
    /// same tile 200 times in a row, and 200 times from two threads, must give
    /// the first result every time.
    #[test]
    #[ignore = "measures"]
    fn repeat_engine() {
        let Some(setup) = setup(Scale::Four) else {
            return;
        };
        let samples = picture::<u16>(1920, 1080, 3, 3);
        let frame = frame(&samples, 1920, 1080, 3, 3);
        let tile = Rect::whole(1920, 1080);
        let first = setup.engine.run(&frame, tile).unwrap();
        let different = (0..200)
            .filter(|_| setup.engine.run(&frame, tile).unwrap() != first)
            .count();
        println!("one thread: {different} of 200 differ");
        let count = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    for _ in 0..100 {
                        if setup.engine.run(&frame, tile).unwrap() != first {
                            count.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                });
            }
        });
        println!(
            "two threads: {} of 200 differ",
            count.load(Ordering::SeqCst)
        );
    }
}
