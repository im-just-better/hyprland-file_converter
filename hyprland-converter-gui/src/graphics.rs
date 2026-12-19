//! What graphics hardware and drivers the system has, a hint for what is
//! missing, and the text of `--graphics`.
//!
//! ncnn only sees the cards that have a Vulkan driver. The kernel knows about
//! all of them, so comparing the two tells the user what to install.

use crate::job::Job;
use crate::ncnn::{self, Gpu, GpuKind};
use crate::tuning;
use crate::upscale::{Scale, card_tile};
use std::cell::Cell;
use std::fmt::Write;
use std::path::Path;

const AMD: u32 = 0x1002;
const NVIDIA: u32 = 0x10de;
const INTEL: u32 = 0x8086;

/// A graphics card that the kernel knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub vendor: u32,
    pub device: u32,
    /// The kernel driver that runs it, such as amdgpu. `None` without one.
    pub kernel_driver: Option<String>,
}

pub fn vendor_name(vendor: u32) -> &'static str {
    match vendor {
        AMD => "AMD",
        NVIDIA => "NVIDIA",
        INTEL => "Intel",
        _ => "Graphics",
    }
}

/// The cards in `/sys/class/drm` (`sys`) of the three makers. Cards that are
/// passed to a virtual machine (vfio-pci) are not for this system.
pub fn cards(sys: &Path) -> Vec<Card> {
    let Ok(entries) = std::fs::read_dir(sys) else {
        return Vec::new();
    };
    let mut numbered: Vec<(u32, Card)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            // `card1`, not `card1-DP-1` or `renderD128`.
            let number = name.strip_prefix("card")?;
            if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let device = entry.path().join("device");
            let hex = |file: &str| {
                let text = std::fs::read_to_string(device.join(file)).ok()?;
                u32::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok()
            };
            let card = Card {
                vendor: hex("vendor").filter(|vendor| [AMD, NVIDIA, INTEL].contains(vendor))?,
                device: hex("device")?,
                kernel_driver: std::fs::read_link(device.join("driver"))
                    .ok()
                    .and_then(|link| Some(link.file_name()?.to_string_lossy().into_owned())),
            };
            if card.kernel_driver.as_deref() == Some("vfio-pci") {
                return None;
            }
            Some((number.parse().ok()?, card))
        })
        .collect();
    numbered.sort_by_key(|(number, _)| *number);
    numbered.into_iter().map(|(_, card)| card).collect()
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
    /// Debian, Ubuntu, Fedora and Red Hat put the Mesa drivers into one package.
    Mesa,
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
            "debian" | "ubuntu" | "fedora" | "rhel" => Some(Family::Mesa),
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
        (AMD, Family::Mesa) => Some("mesa-vulkan-drivers"),
        (AMD, Family::Suse) => Some("libvulkan_radeon"),
        (AMD, Family::Void) => Some("mesa-vulkan-radeon"),
        (AMD, Family::Alpine) => Some("mesa-vulkan-ati"),
        (INTEL, Family::Arch) => Some("vulkan-intel"),
        (INTEL, Family::Mesa) => Some("mesa-vulkan-drivers"),
        (INTEL, Family::Suse) => Some("libvulkan_intel"),
        (INTEL, Family::Void | Family::Alpine) => Some("mesa-vulkan-intel"),
        (NVIDIA, family) if kernel_driver == Some("nouveau") => match family {
            Family::Arch => Some("vulkan-nouveau"),
            Family::Mesa => Some("mesa-vulkan-drivers"),
            Family::Suse => Some("libvulkan_nouveau"),
            Family::Void | Family::Alpine => None,
        },
        (NVIDIA, Family::Arch) => Some("nvidia-utils"),
        _ => None,
    }
}

/// A short line for the wheel about what keeps the card from being used, or
/// `None` when all is well. Only when the card that is used is not a discrete
/// one (`used` is `None` for the processor).
pub fn hint(
    cards: &[Card],
    vulkan: &[Gpu],
    used: Option<&Gpu>,
    os_release: &str,
) -> Option<String> {
    if used.is_some_and(|gpu| gpu.kind == GpuKind::Discrete) {
        return None;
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
    hint(
        &cards(Path::new("/sys/class/drm")),
        vulkan,
        used,
        &os_release(),
    )
}

/// What `--graphics` prints: the hardware, the drivers, and how upscaling runs.
/// Tests the card if that was not done yet, until `job` is cancelled.
pub fn report(job: &Job) -> String {
    let mut text = String::from("Graphics cards\n");
    let found = cards(Path::new("/sys/class/drm"));
    for card in &found {
        let kernel = card
            .kernel_driver
            .as_deref()
            .map_or("no kernel driver".to_string(), |name| {
                format!("kernel driver {name}")
            });
        let _ = writeln!(
            text,
            "  {} {:04x}:{:04x}, {kernel}",
            vendor_name(card.vendor),
            card.vendor,
            card.device
        );
    }
    none_found(&mut text, found.is_empty());

    text.push_str("Vulkan drivers\n");
    let engine = match ncnn::Engine::start() {
        Ok(engine) => engine,
        Err(err) => {
            let _ = writeln!(text, "  {err}");
            return text;
        }
    };
    let (vulkan, chosen) = (engine.cards(), engine.gpu());
    for gpu in &vulkan {
        let used = chosen.as_ref().is_some_and(|used| used.index == gpu.index);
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
    let mut on_card = false;
    let announced = Cell::new(false);
    for scale in [Scale::Two, Scale::Four] {
        let line = match &chosen {
            None => "on the processor".to_string(),
            Some(gpu) => {
                let testing = || {
                    if !announced.replace(true) {
                        eprintln!("Testing the graphics card…");
                    }
                };
                match tuning::choose(scale, gpu, card_tile(gpu), &|| job.is_cancelled(), &testing) {
                    Ok(choice) => {
                        on_card |= choice.settings.is_some();
                        describe(&choice)
                    }
                    Err(err) => format!("not tested: {err}"),
                }
            }
        };
        let _ = writeln!(text, "  {}x: {line}", scale.factor());
    }
    // A test that was stopped says nothing about the driver.
    if job.is_cancelled() {
        return text;
    }
    let used = chosen.as_ref().filter(|_| on_card);
    if let Some(hint) = hint(&found, &vulkan, used, &os_release()) {
        let _ = writeln!(text, "Hint: {hint}");
    }
    text
}

fn none_found(text: &mut String, none: bool) {
    if none {
        text.push_str("  none found\n");
    }
}

/// "on the graphics card, matrix cores, 7.6 megapixels per second".
fn describe(choice: &tuning::Choice) -> String {
    let Some(settings) = choice.settings else {
        return "on the processor".into();
    };
    let how = match settings {
        ncnn::Settings::MATRIX => "matrix cores",
        ncnn::Settings::HALF => "16-bit",
        _ => "32-bit",
    };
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
    use crate::ncnn::Driver;
    use std::fs;
    use std::path::PathBuf;

    fn fake_system(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("graphics-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A card in the fake `/sys/class/drm`; `driver` is a link, as in the real
    /// one.
    fn add_card(sys: &Path, name: &str, vendor: &str, device: &str, driver: Option<&str>) {
        let dir = sys.join(name).join("device");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("vendor"), format!("{vendor}\n")).unwrap();
        fs::write(dir.join("device"), format!("{device}\n")).unwrap();
        if let Some(driver) = driver {
            let target = sys.join("drivers").join(driver);
            fs::create_dir_all(&target).unwrap();
            std::os::unix::fs::symlink(target, dir.join("driver")).unwrap();
        }
    }

    #[test]
    fn cards_are_read_from_the_kernel_tree() {
        let sys = fake_system("sys");
        add_card(&sys, "card1", "0x10de", "0x2504", Some("nvidia"));
        add_card(&sys, "card0", "0x1002", "0x744c", Some("amdgpu"));
        add_card(&sys, "card2", "0x8086", "0x46a6", None);
        add_card(&sys, "card10", "0x1002", "0x67df", Some("radeon"));
        // Not cards of this program: a machine's, other makers, connectors.
        add_card(&sys, "card3", "0x10de", "0x1234", Some("vfio-pci"));
        add_card(&sys, "card4", "0x1af4", "0x1050", Some("virtio-pci"));
        add_card(&sys, "card1-DP-1", "0x10de", "0x2504", Some("nvidia"));
        add_card(&sys, "renderD128", "0x10de", "0x2504", Some("nvidia"));
        add_card(&sys, "card5", "garbage", "0x1", Some("amdgpu"));
        let card = |vendor, device, driver: Option<&str>| Card {
            vendor,
            device,
            kernel_driver: driver.map(str::to_string),
        };
        assert_eq!(
            cards(&sys),
            [
                card(AMD, 0x744c, Some("amdgpu")),
                card(NVIDIA, 0x2504, Some("nvidia")),
                card(INTEL, 0x46a6, None),
                card(AMD, 0x67df, Some("radeon")),
            ]
        );
        assert!(cards(&sys.join("missing")).is_empty());
        let _ = fs::remove_dir_all(&sys);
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
        }
    }

    fn card(vendor: u32, kernel: Option<&str>) -> Card {
        Card {
            vendor,
            device: 1,
            kernel_driver: kernel.map(str::to_string),
        }
    }

    #[test]
    fn the_hint_says_what_is_missing() {
        let arch = "ID=arch\n";
        let amd = vulkan(AMD, GpuKind::Discrete);
        let nvidia = vulkan(NVIDIA, GpuKind::Discrete);
        let hint =
            |cards: &[Card], vulkan: &[Gpu], used: Option<&Gpu>| hint(cards, vulkan, used, arch);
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
            super::hint(&one(Some("amdgpu")), &[], None, "ID=plan9").as_deref(),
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

    #[test]
    fn the_hints_fit_the_wheel() {
        for text in [
            "Old AMD card: needs the amdgpu driver",
            "For your NVIDIA card install nvidia-utils",
            "For your AMD card install mesa-vulkan-drivers",
            "AMD driver failed the test: update it",
        ] {
            assert!(text.chars().count() <= 46, "{text}");
        }
    }

    #[test]
    fn the_settings_are_described_in_words() {
        use crate::ncnn::Settings;
        let choice = |settings, nanoseconds| tuning::Choice {
            settings,
            nanoseconds,
        };
        assert_eq!(
            describe(&choice(Some(Settings::MATRIX), 131.2)),
            "on the graphics card, matrix cores, 7.6 megapixels per second"
        );
        assert_eq!(
            describe(&choice(Some(Settings::HALF), 0.0)),
            "on the graphics card, 16-bit"
        );
        assert_eq!(
            describe(&choice(Some(Settings::SAFE), 250.0)),
            "on the graphics card, 32-bit, 4.0 megapixels per second"
        );
        assert_eq!(
            describe(&choice(Some(Settings::SAFE), 67966.6)),
            "on the graphics card, 32-bit, 0.01 megapixels per second"
        );
        assert_eq!(describe(&choice(None, 0.0)), "on the processor");
    }
}
