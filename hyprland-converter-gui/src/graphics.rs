//! What graphics hardware and drivers the system has, a hint for what is
//! missing, and the text of `--graphics`.
//!
//! Vulkan only sees the cards that have a driver. The kernel knows about
//! all of them, so comparing the two tells the user what to install.

use crate::gpu::{Gpu, GpuKind};
use crate::job::Job;
use crate::ncnn::{self, Settings};
use crate::tuning::{self, Way};
use crate::upscale::{Scale, test_tile};
use crate::vulkan::Vulkan;
use std::cell::Cell;
use std::fmt::Write;
use std::path::{Path, PathBuf};

const AMD: u32 = 0x1002;
const NVIDIA: u32 = 0x10de;
const INTEL: u32 = 0x8086;

/// A graphics card that the kernel knows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Card {
    pub vendor: u32,
    pub device: u32,
    /// The kernel driver that runs it, such as amdgpu. `None` without one.
    pub kernel_driver: Option<String>,
    /// The name of its node in `/dev/dri`, such as `renderD128`.
    pub render: Option<String>,
    /// The user may not open that node: not in the group render.
    pub denied: bool,
}

pub fn vendor_name(vendor: u32) -> &'static str {
    match vendor {
        AMD => "AMD",
        NVIDIA => "NVIDIA",
        INTEL => "Intel",
        _ => "Graphics",
    }
}

/// The display controllers among the PCI devices (`pci`, `/sys/bus/pci/devices`)
/// of the three makers, in the order of their addresses. Not `/sys/class/drm`:
/// NVIDIA without modesetting and cards without a driver are not in there. Cards
/// that are passed to a virtual machine (vfio-pci) are not for this system.
pub fn cards(pci: &Path) -> Vec<Card> {
    let Ok(entries) = std::fs::read_dir(pci) else {
        return Vec::new();
    };
    let mut found: Vec<(String, Card)> = entries
        .flatten()
        .filter_map(|entry| {
            let device = entry.path();
            let hex = |file: &str| {
                let text = std::fs::read_to_string(device.join(file)).ok()?;
                u32::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok()
            };
            // 0x03xxxx: VGA, 3D and other display controllers.
            hex("class").filter(|class| class >> 16 == 3)?;
            let render = std::fs::read_dir(device.join("drm"))
                .ok()
                .and_then(|nodes| {
                    nodes
                        .flatten()
                        .map(|node| node.file_name().to_string_lossy().into_owned())
                        .find(|name| name.starts_with("renderD"))
                });
            let card = Card {
                vendor: hex("vendor").filter(|vendor| [AMD, NVIDIA, INTEL].contains(vendor))?,
                device: hex("device")?,
                kernel_driver: std::fs::read_link(device.join("driver"))
                    .ok()
                    .and_then(|link| Some(link.file_name()?.to_string_lossy().into_owned())),
                render,
                denied: false,
            };
            if card.kernel_driver.as_deref() == Some("vfio-pci") {
                return None;
            }
            Some((entry.file_name().to_string_lossy().into_owned(), card))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.into_iter().map(|(_, card)| card).collect()
}

/// Kernel drivers whose Vulkan driver is in Mesa, and which need the user to
/// be in the group render.
const MESA_KERNEL: [&str; 5] = ["amdgpu", "radeon", "i915", "xe", "nouveau"];

/// Whether the user may not use the render node of `card` in `dev`
/// (`/dev/dri`): opening it read and write says "permission denied".
fn access_denied(card: &Card, dev: &Path) -> bool {
    let Some(render) = &card.render else {
        return false;
    };
    let mesa = card
        .kernel_driver
        .as_deref()
        .is_some_and(|name| MESA_KERNEL.contains(&name));
    mesa && std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dev.join(render))
        .is_err_and(|err| err.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Everything that `hint` looks at, collected first so that it can be pure.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub cards: Vec<Card>,
    pub os_release: String,
    /// The version of the NVIDIA kernel module that is loaded.
    pub module_version: Option<String>,
    /// The version of the NVIDIA libraries that are installed.
    pub library_version: Option<String>,
    /// `libvulkan.so.1` cannot be loaded.
    pub loader_missing: bool,
}

impl Facts {
    pub fn gather() -> Self {
        let mut cards = cards(Path::new("/sys/bus/pci/devices"));
        for card in &mut cards {
            card.denied = access_denied(card, Path::new("/dev/dri"));
        }
        let roots = ["/usr/lib", "/usr/lib64", "/usr/lib/x86_64-linux-gnu"].map(PathBuf::from);
        // SAFETY: loading the loader runs its start-up code only, and it is
        // unloaded again at once.
        let loader = unsafe { libloading::Library::new("libvulkan.so.1") };
        Self {
            cards,
            os_release: os_release(),
            module_version: nvidia_module(Path::new("/sys/module/nvidia/version")),
            library_version: nvidia_library(&roots),
            loader_missing: loader.is_err(),
        }
    }
}

/// The version of the loaded NVIDIA kernel module, from its file in `/sys`.
fn nvidia_module(file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    Some(text.trim().to_string()).filter(|version| !version.is_empty())
}

/// The version of the installed NVIDIA libraries: `libGLX_nvidia.so.0` is a
/// link to `libGLX_nvidia.so.<version>`, in one of `roots` or in its
/// `nvidia/current` (Debian).
fn nvidia_library(roots: &[PathBuf]) -> Option<String> {
    roots.iter().find_map(|root| {
        ["", "nvidia/current"].into_iter().find_map(|folder| {
            let link = std::fs::read_link(root.join(folder).join("libGLX_nvidia.so.0")).ok()?;
            let name = link.file_name()?.to_string_lossy().into_owned();
            let version = name.strip_prefix("libGLX_nvidia.so.")?;
            Some(version.to_string()).filter(|version| !version.is_empty())
        })
    })
}

/// How old an NVIDIA card is, which tells which driver series still supports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Generation {
    /// Fermi and older: no Vulkan at all.
    TooOld,
    /// Kepler: the 470 series.
    Kepler,
    /// Maxwell to Volta: the 580 series.
    MaxwellToVolta,
    /// Turing and newer.
    Current,
}

fn generation(device: u32) -> Generation {
    match device {
        0x0fc0..=0x103f | 0x1180..=0x11ff | 0x1280..=0x133f => Generation::Kepler,
        0x1340..=0x1dff => Generation::MaxwellToVolta,
        0x1e00.. => Generation::Current,
        _ => Generation::TooOld,
    }
}

/// The text of `/etc/os-release`.
pub fn os_release() -> String {
    ["/etc/os-release", "/usr/lib/os-release"]
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Arch,
    /// Debian and Ubuntu, and Fedora and Red Hat, put the Mesa drivers into one
    /// package.
    Debian,
    Fedora,
    Suse,
    Void,
    Alpine,
}

/// The first of `ID` and the words of `ID_LIKE` that is a known system.
fn family(os_release: &str) -> Option<Family> {
    let value = |key: &str| {
        os_release
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .map(|value| value.trim().trim_matches(['"', '\'']).to_string())
            .unwrap_or_default()
    };
    let (id, like) = (value("ID"), value("ID_LIKE"));
    std::iter::once(id.as_str())
        .chain(like.split_whitespace())
        .find_map(|word| match word {
            "arch" => Some(Family::Arch),
            "debian" | "ubuntu" => Some(Family::Debian),
            "fedora" | "rhel" => Some(Family::Fedora),
            "suse" => Some(Family::Suse),
            word if word.starts_with("opensuse") => Some(Family::Suse),
            "void" => Some(Family::Void),
            "alpine" => Some(Family::Alpine),
            _ => None,
        })
}

/// The package that has the Vulkan driver for a card of `vendor`, for the
/// system that `os_release` describes. `None` where it is not known.
pub fn package(vendor: u32, kernel_driver: Option<&str>, os_release: &str) -> Option<&'static str> {
    let family = family(os_release)?;
    match (vendor, family) {
        (AMD, Family::Arch) => Some("vulkan-radeon"),
        (AMD, Family::Debian | Family::Fedora) => Some("mesa-vulkan-drivers"),
        (AMD, Family::Suse) => Some("libvulkan_radeon"),
        (AMD, Family::Void) => Some("mesa-vulkan-radeon"),
        (AMD, Family::Alpine) => Some("mesa-vulkan-ati"),
        (INTEL, Family::Arch) => Some("vulkan-intel"),
        (INTEL, Family::Debian | Family::Fedora) => Some("mesa-vulkan-drivers"),
        (INTEL, Family::Suse) => Some("libvulkan_intel"),
        (INTEL, Family::Void | Family::Alpine) => Some("mesa-vulkan-intel"),
        (NVIDIA, family) if kernel_driver == Some("nouveau") => match family {
            Family::Arch => Some("vulkan-nouveau"),
            Family::Debian | Family::Fedora => Some("mesa-vulkan-drivers"),
            Family::Suse => Some("libvulkan_nouveau"),
            Family::Void | Family::Alpine => None,
        },
        (NVIDIA, Family::Arch) => Some("nvidia-utils"),
        _ => None,
    }
}

/// Whether `os_release` is Ubuntu or built on it, which names its NVIDIA
/// packages differently from Debian.
fn is_ubuntu(os_release: &str) -> bool {
    let value = |key: &str| {
        os_release
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .unwrap_or_default()
            .trim()
            .trim_matches(['"', '\''])
            .to_string()
    };
    value("ID") == "ubuntu"
        || value("ID_LIKE")
            .split_whitespace()
            .any(|word| word == "ubuntu")
}

/// The package with the NVIDIA libraries that belong to the kernel module of
/// `module` version, which is loaded and cannot be changed without a restart.
fn library_package(os_release: &str, module: Option<&str>) -> Option<String> {
    let major: Option<u32> = module.and_then(|version| version.split('.').next()?.parse().ok());
    match family(os_release)? {
        Family::Arch => Some(
            match major {
                Some(470..=479) => "nvidia-470xx-utils",
                Some(580..=589) => "nvidia-580xx-utils",
                _ => "nvidia-utils",
            }
            .to_string(),
        ),
        Family::Debian if is_ubuntu(os_release) => Some(format!("libnvidia-gl-{}", major?)),
        Family::Debian => Some("nvidia-vulkan-icd".to_string()),
        _ => None,
    }
}

/// The package with the NVIDIA kernel driver for a card of this age, where it is
/// not installed at all. Only known for Arch.
fn driver_package(os_release: &str, device: u32) -> Option<&'static str> {
    (family(os_release)? == Family::Arch).then_some(())?;
    match generation(device) {
        Generation::Current => Some("nvidia-open"),
        Generation::MaxwellToVolta => Some("nvidia-580xx-dkms"),
        Generation::Kepler => Some("nvidia-470xx-dkms"),
        Generation::TooOld => None,
    }
}

/// What to do when the Vulkan loader itself is not there.
fn loader_hint(os_release: &str) -> String {
    let package = match family(os_release) {
        Some(Family::Arch) => "vulkan-icd-loader",
        Some(Family::Debian | Family::Suse) => "libvulkan1",
        Some(Family::Fedora | Family::Void | Family::Alpine) => "vulkan-loader",
        None => return "The Vulkan loader is missing".to_string(),
    };
    format!("Install {package}")
}

/// What is wrong with a card of NVIDIA that has no Vulkan device. `None` where
/// nothing particular is known.
fn nvidia_hint(card: &Card, facts: &Facts) -> Option<String> {
    let kernel = card.kernel_driver.as_deref();
    let os = &facts.os_release;
    if generation(card.device) == Generation::TooOld {
        return Some("Your NVIDIA card is too old for Vulkan".to_string());
    }
    match kernel {
        Some("nvidia") => match (&facts.module_version, &facts.library_version) {
            (Some(module), Some(library)) if module != library => {
                Some("NVIDIA driver updated: restart your PC".to_string())
            }
            (_, None) => library_package(os, facts.module_version.as_deref())
                .map(|package| format!("For your NVIDIA card install {package}")),
            _ => None,
        },
        None => Some(match driver_package(os, card.device) {
            Some(package) => format!("No NVIDIA driver: install {package}"),
            None => "No driver for your NVIDIA card".to_string(),
        }),
        Some(_) => None,
    }
}

/// A short line for the wheel about what keeps the card from being used, or
/// `None` when all is well. Only when the card that is used is not a discrete
/// one (`used` is `None` for the processor).
pub fn hint(facts: &Facts, vulkan: &[Gpu], used: Option<&Gpu>) -> Option<String> {
    if used.is_some_and(|gpu| gpu.kind == GpuKind::Discrete) {
        return None;
    }
    let (cards, os_release) = (&facts.cards, facts.os_release.as_str());
    // Nothing else can work without the loader.
    if used.is_none() && facts.loader_missing && !cards.is_empty() {
        return Some(loader_hint(os_release));
    }
    // A driver that is there but did not pass the test is a better answer than
    // the driver of another card that is missing.
    if used.is_none()
        && let Some(gpu) = vulkan.iter().find(|gpu| gpu.kind != GpuKind::Processor)
    {
        return Some(format!(
            "{} driver failed the test: update it",
            vendor_name(gpu.vendor)
        ));
    }
    let has_driver = |vendor: u32| {
        vulkan
            .iter()
            .any(|gpu| gpu.kind != GpuKind::Processor && gpu.vendor == vendor)
    };
    // An integrated card is no loss when a discrete one is in use, so Intel
    // only counts when nothing is.
    let vendors = [AMD, NVIDIA, INTEL]
        .into_iter()
        .filter(|vendor| *vendor != INTEL || used.is_none());
    for vendor in vendors {
        let Some(card) = cards.iter().find(|card| card.vendor == vendor) else {
            continue;
        };
        if has_driver(vendor) {
            continue;
        }
        let name = vendor_name(vendor);
        let kernel = card.kernel_driver.as_deref();
        if vendor == NVIDIA
            && let Some(text) = nvidia_hint(card, facts).filter(|_| kernel != Some("nouveau"))
        {
            return Some(text);
        }
        if card.denied {
            return Some(format!("No access to {name} card: join group render"));
        }
        return Some(match (kernel, package(vendor, kernel, os_release)) {
            (Some("radeon"), _) if vendor == AMD => {
                "Old AMD card: needs the amdgpu driver".to_string()
            }
            (None, _) => format!("No driver for your {name} card"),
            (Some(_), Some(package)) => format!("For your {name} card install {package}"),
            (Some(_), None) => format!("Your {name} card has no Vulkan driver"),
        });
    }
    None
}

/// The hint for this system.
pub fn hint_here(vulkan: &[Gpu], used: Option<&Gpu>) -> Option<String> {
    if used.is_some_and(|gpu| gpu.kind == GpuKind::Discrete) {
        return None;
    }
    hint(&Facts::gather(), vulkan, used)
}

/// The "Graphics cards" part of the report.
fn cards_section(text: &mut String, facts: &Facts) {
    text.push_str("Graphics cards\n");
    for card in &facts.cards {
        let mut kernel = card
            .kernel_driver
            .as_deref()
            .map_or("no kernel driver".to_string(), |name| {
                format!("kernel driver {name}")
            });
        if card.vendor == NVIDIA && card.kernel_driver.as_deref() == Some("nvidia") {
            if let Some(module) = &facts.module_version {
                let _ = write!(kernel, " {module}");
            }
            // The libraries of another version only work after a restart.
            match (&facts.module_version, &facts.library_version) {
                (module, Some(library)) if module.as_ref() != Some(library) => {
                    let _ = write!(kernel, ", installed libraries {library}");
                }
                (_, None) => kernel.push_str(", no libraries installed"),
                _ => {}
            }
        }
        let _ = writeln!(
            text,
            "  {} {:04x}:{:04x}, {kernel}",
            vendor_name(card.vendor),
            card.vendor,
            card.device
        );
    }
    none_found(text, facts.cards.is_empty());
}

/// What `--graphics` prints when the driver crashed while it started: all that
/// is known without it.
pub fn report_after_crash() -> String {
    let facts = Facts::gather();
    let mut text = String::new();
    cards_section(&mut text, &facts);
    text.push_str("Vulkan drivers\n  the driver crashed while starting\n");
    text.push_str("Hint: update your graphics driver\n");
    text
}

/// What `--graphics` prints: the hardware, the drivers, and how upscaling runs.
/// Tests the card if that was not done yet, until `job` is cancelled. Runs in
/// the worker `--graphics-worker`, which may crash in a driver.
pub fn report(job: &Job) -> String {
    let facts = Facts::gather();
    let mut text = String::new();
    cards_section(&mut text, &facts);

    text.push_str("Vulkan drivers\n");
    let started = match Vulkan::start() {
        Ok(started) => started,
        Err(err) => {
            let _ = writeln!(text, "  {err}");
            return text;
        }
    };
    let (vulkan, usable) = (started.cards(), started.usable());
    for gpu in &vulkan {
        let used = usable.first().is_some_and(|used| used.index == gpu.index);
        let _ = writeln!(
            text,
            "  {}: {} {}{}",
            gpu.name,
            gpu.driver,
            gpu.version_text(),
            if used { ", used" } else { "" }
        );
    }
    none_found(&mut text, vulkan.is_empty());

    text.push_str("Upscaling\n");
    let (mut used, mut all_slow) = (None, true);
    let announced = Cell::new(false);
    // Some cards can only be driven by ncnn.
    if let Some(why) = ncnn::missing().filter(|_| usable.iter().any(|gpu| !gpu.engine)) {
        let _ = writeln!(text, "  {why}");
    }
    for scale in [Scale::Two, Scale::Four] {
        let mut line = "on the processor".to_string();
        let mut skipped = Vec::new();
        for (place, candidate) in usable.iter().enumerate() {
            let gpu = started.with_memory(candidate);
            let testing = || {
                if !announced.replace(true) && !crate::worker::is_worker() {
                    eprintln!("Testing the graphics card…");
                }
            };
            let tile = test_tile(&gpu);
            let result = tuning::choose(
                scale,
                &started,
                &gpu,
                tile,
                &|| job.is_cancelled(),
                &testing,
            );
            skipped.extend(tuning::skipped(&tuning::key(scale, &gpu)));
            match result {
                Ok(choice) if choice.way.is_some() => {
                    line = describe(&choice);
                    if place > 0 {
                        let _ = write!(line, " ({})", gpu.name);
                    }
                    used.get_or_insert(gpu);
                    all_slow = false;
                    break;
                }
                Ok(choice) => {
                    all_slow &= choice.slow();
                    if place == 0 {
                        line = describe(&choice);
                    }
                }
                Err(err) => {
                    line = format!("not tested: {err}");
                    break;
                }
            }
        }
        let _ = writeln!(text, "  {}x: {line}", scale.factor());
        for name in skipped {
            let how = way_in_words(Way::from_name(&name));
            let _ = writeln!(text, "  {how} crashed the driver and is skipped");
        }
    }
    // A test that was stopped says nothing about the driver.
    if job.is_cancelled() {
        return text;
    }
    // A processor that is simply faster is no failure of the driver.
    if used.is_none() && !usable.is_empty() && all_slow {
        return text;
    }
    if let Some(hint) = hint(&facts, &vulkan, used.as_ref()) {
        let _ = writeln!(text, "Hint: {hint}");
    }
    text
}

fn none_found(text: &mut String, none: bool) {
    if none {
        text.push_str("  none found\n");
    }
}

/// How a way is called to the user.
fn way_in_words(way: Option<Way>) -> &'static str {
    match way {
        Some(Way::Engine) => "own engine",
        Some(Way::Ncnn(Settings::MATRIX)) => "matrix cores",
        Some(Way::Ncnn(Settings::HALF)) => "16-bit",
        _ => "32-bit",
    }
}

/// "on the graphics card, matrix cores, 7.6 megapixels per second".
fn describe(choice: &tuning::Choice) -> String {
    let Some(way) = choice.way else {
        return match choice.why {
            tuning::Why::Slow => "on the processor, which is faster here",
            tuning::Why::Wrong => "on the processor, as the card gave wrong results",
        }
        .into();
    };
    let how = way_in_words(Some(way));
    let mut line = format!("on the graphics card, {how}");
    if choice.nanoseconds > 0.0 {
        let megapixels = 1000.0 / choice.nanoseconds;
        // A slow card (a software driver) would show as 0.0.
        let digits = if megapixels < 1.0 { 2 } else { 1 };
        let _ = write!(line, ", {megapixels:.digits$} megapixels per second");
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::Driver;
    use std::fs;
    use std::path::PathBuf;

    fn fake_system(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("graphics-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A device in the fake `/sys/bus/pci/devices`; `driver` is a link, as in the
    /// real one, and `render` a node under `drm`.
    fn add_device(
        sys: &Path,
        address: &str,
        class: &str,
        ids: (&str, &str),
        driver: Option<&str>,
        render: Option<&str>,
    ) {
        let dir = sys.join(address);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("class"), format!("{class}\n")).unwrap();
        fs::write(dir.join("vendor"), format!("{}\n", ids.0)).unwrap();
        fs::write(dir.join("device"), format!("{}\n", ids.1)).unwrap();
        if let Some(driver) = driver {
            let target = sys.join("drivers").join(driver);
            fs::create_dir_all(&target).unwrap();
            std::os::unix::fs::symlink(target, dir.join("driver")).unwrap();
        }
        if let Some(render) = render {
            fs::create_dir_all(dir.join("drm").join(render)).unwrap();
            fs::create_dir_all(dir.join("drm").join("card1")).unwrap();
        }
    }

    #[test]
    fn cards_are_read_from_the_pci_tree() {
        let sys = fake_system("sys");
        add_device(
            &sys,
            "0000:03:00.0",
            "0x030000",
            ("0x10de", "0x2504"),
            Some("nvidia"),
            Some("renderD129"),
        );
        add_device(
            &sys,
            "0000:01:00.0",
            "0x030000",
            ("0x1002", "0x744c"),
            Some("amdgpu"),
            Some("renderD128"),
        );
        // Without a driver, so not in /sys/class/drm; and a 3D controller.
        add_device(
            &sys,
            "0000:00:02.0",
            "0x038000",
            ("0x8086", "0x46a6"),
            None,
            None,
        );
        add_device(
            &sys,
            "0000:0a:00.0",
            "0x030200",
            ("0x1002", "0x67df"),
            Some("radeon"),
            None,
        );
        // Not cards of this program: a machine's, other makers, other classes.
        add_device(
            &sys,
            "0000:04:00.0",
            "0x030000",
            ("0x10de", "0x1234"),
            Some("vfio-pci"),
            None,
        );
        add_device(
            &sys,
            "0000:05:00.0",
            "0x030000",
            ("0x1af4", "0x1050"),
            Some("virtio-pci"),
            None,
        );
        add_device(
            &sys,
            "0000:06:00.1",
            "0x040300",
            ("0x10de", "0x228b"),
            Some("snd_hda_intel"),
            None,
        );
        add_device(
            &sys,
            "0000:07:00.0",
            "0x020000",
            ("0x8086", "0x15f3"),
            Some("igc"),
            None,
        );
        add_device(
            &sys,
            "0000:08:00.0",
            "0x030000",
            ("garbage", "0x1"),
            Some("amdgpu"),
            None,
        );
        let card = |vendor, device, driver: Option<&str>, render: Option<&str>| Card {
            vendor,
            device,
            kernel_driver: driver.map(str::to_string),
            render: render.map(str::to_string),
            denied: false,
        };
        // In the order of the addresses, whichever is the boot card.
        assert_eq!(
            cards(&sys),
            [
                card(INTEL, 0x46a6, None, None),
                card(AMD, 0x744c, Some("amdgpu"), Some("renderD128")),
                card(NVIDIA, 0x2504, Some("nvidia"), Some("renderD129")),
                card(AMD, 0x67df, Some("radeon"), None),
            ]
        );
        assert!(cards(&sys.join("missing")).is_empty());
        let _ = fs::remove_dir_all(&sys);
    }

    #[test]
    fn the_nvidia_libraries_are_found_by_their_link() {
        let root = fake_system("library");
        let (lib, debian) = (root.join("lib"), root.join("lib64/nvidia/current"));
        fs::create_dir_all(&lib).unwrap();
        fs::create_dir_all(&debian).unwrap();
        let roots = [root.join("none"), lib.clone(), root.join("lib64")];
        assert_eq!(nvidia_library(&roots), None);
        std::os::unix::fs::symlink("libGLX_nvidia.so.580.82.09", lib.join("libGLX_nvidia.so.0"))
            .unwrap();
        assert_eq!(nvidia_library(&roots).as_deref(), Some("580.82.09"));
        // Debian keeps them in a folder of their own.
        let _ = fs::remove_file(lib.join("libGLX_nvidia.so.0"));
        std::os::unix::fs::symlink(
            "libGLX_nvidia.so.470.256.02",
            debian.join("libGLX_nvidia.so.0"),
        )
        .unwrap();
        assert_eq!(nvidia_library(&roots).as_deref(), Some("470.256.02"));
        // A link to something else is no version.
        let _ = fs::remove_file(debian.join("libGLX_nvidia.so.0"));
        std::os::unix::fs::symlink("libother.so", debian.join("libGLX_nvidia.so.0")).unwrap();
        assert_eq!(nvidia_library(&roots), None);

        let module = root.join("version");
        assert_eq!(nvidia_module(&module), None);
        fs::write(&module, "580.82.09\n").unwrap();
        assert_eq!(nvidia_module(&module).as_deref(), Some("580.82.09"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nvidia_cards_are_sorted_into_generations() {
        assert_eq!(generation(0x0a20), Generation::TooOld);
        assert_eq!(generation(0x0fbf), Generation::TooOld);
        assert_eq!(generation(0x0fc0), Generation::Kepler);
        assert_eq!(generation(0x103f), Generation::Kepler);
        assert_eq!(generation(0x1040), Generation::TooOld);
        assert_eq!(generation(0x1180), Generation::Kepler);
        assert_eq!(generation(0x1340), Generation::MaxwellToVolta);
        assert_eq!(generation(0x1c03), Generation::MaxwellToVolta);
        assert_eq!(generation(0x1dff), Generation::MaxwellToVolta);
        assert_eq!(generation(0x1e04), Generation::Current);
        assert_eq!(generation(0x2504), Generation::Current);
    }

    #[test]
    fn a_render_node_that_is_not_allowed_is_found() {
        let dev = fake_system("dev");
        let node = dev.join("renderD128");
        fs::write(&node, "").unwrap();
        let card = |driver: &str, render: Option<&str>| Card {
            kernel_driver: Some(driver.into()),
            render: render.map(str::to_string),
            ..Card::default()
        };
        // Readable: fine. (As root, nothing is denied, so only this is certain.)
        assert!(!access_denied(&card("amdgpu", Some("renderD128")), &dev));
        // No node, or a driver of another kind, or no such file: nothing to say.
        assert!(!access_denied(&card("amdgpu", None), &dev));
        assert!(!access_denied(&card("nvidia", Some("renderD128")), &dev));
        assert!(!access_denied(&card("amdgpu", Some("renderD129")), &dev));
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&node, fs::Permissions::from_mode(0o000)).unwrap();
        // SAFETY: takes nothing and cannot fail.
        let root = unsafe { nix::libc::geteuid() } == 0;
        assert_eq!(
            access_denied(&card("amdgpu", Some("renderD128")), &dev),
            !root
        );
        assert_eq!(
            access_denied(&card("i915", Some("renderD128")), &dev),
            !root
        );
        assert!(!access_denied(&card("nvidia", Some("renderD128")), &dev));
        let _ = fs::remove_dir_all(&dev);
    }

    #[test]
    fn the_package_depends_on_the_system_and_the_card() {
        let os = |text: &str| text.to_string();
        let arch = os("NAME=\"EndeavourOS\"\nID=\"endeavouros\"\nID_LIKE=\"arch\"\n");
        let ubuntu = os("ID=ubuntu\nID_LIKE=debian\n");
        let mint = os("ID=linuxmint\nID_LIKE=\"ubuntu debian\"\n");
        let suse = os("ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\n");
        let fedora = os("ID=fedora\n");
        let void = os("ID=void\n");
        let alpine = os("ID=alpine\n");
        assert_eq!(package(AMD, Some("amdgpu"), &arch), Some("vulkan-radeon"));
        assert_eq!(package(AMD, None, &ubuntu), Some("mesa-vulkan-drivers"));
        assert_eq!(package(AMD, None, &mint), Some("mesa-vulkan-drivers"));
        assert_eq!(package(AMD, None, &fedora), Some("mesa-vulkan-drivers"));
        assert_eq!(package(AMD, None, &suse), Some("libvulkan_radeon"));
        assert_eq!(package(AMD, None, &void), Some("mesa-vulkan-radeon"));
        assert_eq!(package(AMD, None, &alpine), Some("mesa-vulkan-ati"));
        assert_eq!(package(INTEL, None, &arch), Some("vulkan-intel"));
        assert_eq!(package(INTEL, None, &fedora), Some("mesa-vulkan-drivers"));
        assert_eq!(package(INTEL, None, &suse), Some("libvulkan_intel"));
        assert_eq!(package(INTEL, None, &void), Some("mesa-vulkan-intel"));
        assert_eq!(package(INTEL, None, &alpine), Some("mesa-vulkan-intel"));
        assert_eq!(package(NVIDIA, Some("nvidia"), &arch), Some("nvidia-utils"));
        assert_eq!(package(NVIDIA, None, &arch), Some("nvidia-utils"));
        assert_eq!(
            package(NVIDIA, Some("nouveau"), &arch),
            Some("vulkan-nouveau")
        );
        assert_eq!(
            package(NVIDIA, Some("nouveau"), &ubuntu),
            Some("mesa-vulkan-drivers")
        );
        assert_eq!(
            package(NVIDIA, Some("nouveau"), &suse),
            Some("libvulkan_nouveau")
        );
        assert_eq!(package(NVIDIA, Some("nouveau"), &void), None);
        assert_eq!(package(NVIDIA, Some("nvidia"), &ubuntu), None);
        assert_eq!(package(AMD, None, "ID=plan9\n"), None);
        assert_eq!(package(AMD, None, ""), None);
    }

    fn vulkan(vendor: u32, kind: GpuKind) -> Gpu {
        Gpu {
            index: 0,
            kind,
            memory: 0,
            vendor,
            device: 1,
            name: "card".into(),
            driver: Driver::Radv,
            driver_version: 0,
            half: false,
            matrix: false,
            engine: false,
        }
    }

    fn card(vendor: u32, kernel: Option<&str>) -> Card {
        Card {
            vendor,
            device: 0x2504,
            kernel_driver: kernel.map(str::to_string),
            ..Card::default()
        }
    }

    fn facts(cards: &[Card], os_release: &str) -> Facts {
        Facts {
            cards: cards.to_vec(),
            os_release: os_release.to_string(),
            ..Facts::default()
        }
    }

    #[test]
    fn the_hint_says_what_is_missing() {
        let arch = "ID=arch\n";
        let amd = vulkan(AMD, GpuKind::Discrete);
        let nvidia = vulkan(NVIDIA, GpuKind::Discrete);
        let hint = |cards: &[Card], vulkan: &[Gpu], used: Option<&Gpu>| {
            hint(&facts(cards, arch), vulkan, used)
        };
        // All well: a discrete card is used.
        let both = [card(AMD, Some("amdgpu")), card(NVIDIA, Some("nvidia"))];
        assert_eq!(hint(&both, std::slice::from_ref(&amd), Some(&amd)), None);
        // A missing driver, by what the kernel says.
        let one = |kernel| [card(AMD, kernel)];
        assert_eq!(
            hint(&one(Some("radeon")), &[], None).as_deref(),
            Some("Old AMD card: needs the amdgpu driver")
        );
        assert_eq!(
            hint(&one(None), &[], None).as_deref(),
            Some("No driver for your AMD card")
        );
        assert_eq!(
            hint(&one(Some("amdgpu")), &[], None).as_deref(),
            Some("For your AMD card install vulkan-radeon")
        );
        assert_eq!(
            super::hint(&facts(&one(Some("amdgpu")), "ID=plan9"), &[], None).as_deref(),
            Some("Your AMD card has no Vulkan driver")
        );
        // AMD comes before NVIDIA; NVIDIA is named when it is the one missing.
        assert_eq!(
            hint(&both, &[], None).as_deref(),
            Some("For your AMD card install vulkan-radeon")
        );
        let integrated = vulkan(AMD, GpuKind::Integrated);
        assert_eq!(
            hint(&both, std::slice::from_ref(&integrated), Some(&integrated)).as_deref(),
            Some("For your NVIDIA card install nvidia-utils")
        );
        // A software driver is no driver for the card.
        let soft = vulkan(AMD, GpuKind::Processor);
        assert_eq!(
            hint(&one(Some("amdgpu")), &[soft], None).as_deref(),
            Some("For your AMD card install vulkan-radeon")
        );
        // Intel only matters when nothing is used.
        let intel = [card(INTEL, Some("i915"))];
        assert_eq!(
            hint(&intel, &[], None).as_deref(),
            Some("For your Intel card install vulkan-intel")
        );
        assert_eq!(hint(&intel, &[], Some(&integrated)), None);
        // A driver that is there but did not pass the test, even when the kernel
        // knows a card of another maker that has no driver at all.
        assert_eq!(
            hint(&both, std::slice::from_ref(&amd), None).as_deref(),
            Some("AMD driver failed the test: update it")
        );
        assert_eq!(
            hint(&both, &[amd.clone(), nvidia], None).as_deref(),
            Some("AMD driver failed the test: update it")
        );
        assert_eq!(
            hint(&[], &[amd], None).as_deref(),
            Some("AMD driver failed the test: update it")
        );
        // No card at all: nothing to say.
        assert_eq!(hint(&[], &[], None), None);
    }

    fn nvidia_card(device: u32, kernel: Option<&str>) -> Card {
        Card {
            vendor: NVIDIA,
            device,
            kernel_driver: kernel.map(str::to_string),
            ..Card::default()
        }
    }

    #[test]
    fn nvidia_hints_follow_the_age_the_versions_and_the_system() {
        let arch = "ID=arch\n";
        let ubuntu = "ID=ubuntu\nID_LIKE=debian\n";
        let mint = "ID=linuxmint\nID_LIKE=\"ubuntu debian\"\n";
        let debian = "ID=debian\n";
        let fedora = "ID=fedora\n";
        let hint = |card: Card, module: Option<&str>, library: Option<&str>, os: &str| {
            let facts = Facts {
                cards: vec![card],
                os_release: os.to_string(),
                module_version: module.map(str::to_string),
                library_version: library.map(str::to_string),
                loader_missing: false,
            };
            hint(&facts, &[], None)
        };
        let new = 0x2504;
        // Too old beats everything.
        assert_eq!(
            hint(nvidia_card(0x0a20, Some("nvidia")), None, None, arch).as_deref(),
            Some("Your NVIDIA card is too old for Vulkan")
        );
        assert_eq!(
            hint(nvidia_card(0x06c0, None), None, None, arch).as_deref(),
            Some("Your NVIDIA card is too old for Vulkan")
        );
        // The module and the libraries are of different versions: restart.
        assert_eq!(
            hint(
                nvidia_card(new, Some("nvidia")),
                Some("580.82.09"),
                Some("580.95.05"),
                arch
            )
            .as_deref(),
            Some("NVIDIA driver updated: restart your PC")
        );
        // The libraries are missing: the package of the loaded module's series.
        let missing = |os, module| hint(nvidia_card(new, Some("nvidia")), module, None, os);
        assert_eq!(
            missing(arch, Some("470.256.02")).as_deref(),
            Some("For your NVIDIA card install nvidia-470xx-utils")
        );
        assert_eq!(
            missing(arch, Some("580.82.09")).as_deref(),
            Some("For your NVIDIA card install nvidia-580xx-utils")
        );
        assert_eq!(
            missing(arch, Some("590.48.01")).as_deref(),
            Some("For your NVIDIA card install nvidia-utils")
        );
        assert_eq!(
            missing(arch, None).as_deref(),
            Some("For your NVIDIA card install nvidia-utils")
        );
        assert_eq!(
            missing(debian, Some("550.1")).as_deref(),
            Some("For your NVIDIA card install nvidia-vulkan-icd")
        );
        assert_eq!(
            missing(ubuntu, Some("550.120")).as_deref(),
            Some("For your NVIDIA card install libnvidia-gl-550")
        );
        assert_eq!(
            missing(mint, Some("535.1")).as_deref(),
            Some("For your NVIDIA card install libnvidia-gl-535")
        );
        // Nothing is known of Fedora's packages.
        assert_eq!(
            missing(fedora, Some("550.1")).as_deref(),
            Some("Your NVIDIA card has no Vulkan driver")
        );
        // Everything in order, and still no device: the usual answer.
        assert_eq!(
            hint(
                nvidia_card(new, Some("nvidia")),
                Some("580.1"),
                Some("580.1"),
                arch
            )
            .as_deref(),
            Some("For your NVIDIA card install nvidia-utils")
        );
        // No kernel driver: the package by the age of the card.
        let none = |device, os| hint(nvidia_card(device, None), None, None, os);
        assert_eq!(
            none(new, arch).as_deref(),
            Some("No NVIDIA driver: install nvidia-open")
        );
        assert_eq!(
            none(0x1c03, arch).as_deref(),
            Some("No NVIDIA driver: install nvidia-580xx-dkms")
        );
        assert_eq!(
            none(0x1180, arch).as_deref(),
            Some("No NVIDIA driver: install nvidia-470xx-dkms")
        );
        assert_eq!(
            none(new, ubuntu).as_deref(),
            Some("No driver for your NVIDIA card")
        );
        // Nouveau is as before.
        assert_eq!(
            hint(nvidia_card(new, Some("nouveau")), None, None, arch).as_deref(),
            Some("For your NVIDIA card install vulkan-nouveau")
        );
    }

    #[test]
    fn a_card_that_may_not_be_opened_says_to_join_the_group() {
        let arch = "ID=arch\n";
        let denied = |vendor, kernel: &str| Card {
            vendor,
            device: 0x744c,
            kernel_driver: Some(kernel.into()),
            render: Some("renderD128".into()),
            denied: true,
        };
        let hint = |card: Card| hint(&facts(&[card], arch), &[], None);
        assert_eq!(
            hint(denied(AMD, "amdgpu")).as_deref(),
            Some("No access to AMD card: join group render")
        );
        assert_eq!(
            hint(denied(INTEL, "xe")).as_deref(),
            Some("No access to Intel card: join group render")
        );
        assert_eq!(
            hint(denied(INTEL, "i915")).as_deref(),
            Some("No access to Intel card: join group render")
        );
    }

    #[test]
    fn a_missing_loader_comes_before_everything_when_no_card_is_used() {
        let hint = |os: &str, cards: &[Card], used: Option<&Gpu>| {
            let mut facts = facts(cards, os);
            facts.loader_missing = true;
            hint(&facts, &[], used)
        };
        let amd = [card(AMD, Some("amdgpu"))];
        let says = |os: &str| hint(os, &amd, None);
        assert_eq!(
            says("ID=arch\n").as_deref(),
            Some("Install vulkan-icd-loader")
        );
        assert_eq!(says("ID=ubuntu\n").as_deref(), Some("Install libvulkan1"));
        assert_eq!(says("ID=debian\n").as_deref(), Some("Install libvulkan1"));
        assert_eq!(
            says("ID=\"opensuse-leap\"\nID_LIKE=\"suse opensuse\"\n").as_deref(),
            Some("Install libvulkan1")
        );
        for id in ["fedora", "void", "alpine"] {
            assert_eq!(
                says(&format!("ID={id}\n")).as_deref(),
                Some("Install vulkan-loader")
            );
        }
        assert_eq!(
            says("ID=plan9\n").as_deref(),
            Some("The Vulkan loader is missing")
        );
        // A card in use means that the loader works; no card, nothing to say.
        let integrated = vulkan(AMD, GpuKind::Integrated);
        assert_ne!(
            hint("ID=arch\n", &amd, Some(&integrated)).as_deref(),
            Some("Install vulkan-icd-loader")
        );
        assert_eq!(hint("ID=arch\n", &[], None), None);
    }

    #[test]
    fn the_hints_fit_the_wheel() {
        for text in [
            "Old AMD card: needs the amdgpu driver",
            "For your NVIDIA card install nvidia-utils",
            "For your AMD card install mesa-vulkan-drivers",
            "AMD driver failed the test: update it",
            "For your NVIDIA card install nvidia-580xx-utils",
            "No access to Intel card: join group render",
        ] {
            assert!(text.chars().count() <= 50, "{text}");
        }
    }

    #[test]
    fn the_ways_are_described_in_words() {
        let choice = |way, nanoseconds| tuning::Choice {
            way,
            nanoseconds,
            why: tuning::Why::Wrong,
        };
        assert_eq!(
            describe(&choice(Some(Way::Ncnn(Settings::MATRIX)), 131.2)),
            "on the graphics card, matrix cores, 7.6 megapixels per second"
        );
        assert_eq!(
            describe(&choice(Some(Way::Ncnn(Settings::HALF)), 0.0)),
            "on the graphics card, 16-bit"
        );
        assert_eq!(
            describe(&choice(Some(Way::Ncnn(Settings::SAFE)), 250.0)),
            "on the graphics card, 32-bit, 4.0 megapixels per second"
        );
        assert_eq!(
            describe(&choice(Some(Way::Ncnn(Settings::SAFE)), 67966.6)),
            "on the graphics card, 32-bit, 0.01 megapixels per second"
        );
        assert_eq!(
            describe(&choice(Some(Way::Engine), 27.0)),
            "on the graphics card, own engine, 37.0 megapixels per second"
        );
        assert_eq!(
            describe(&choice(None, 0.0)),
            "on the processor, as the card gave wrong results"
        );
        let slow = tuning::Choice {
            way: None,
            nanoseconds: 0.0,
            why: tuning::Why::Slow,
        };
        assert_eq!(describe(&slow), "on the processor, which is faster here");
    }
}
