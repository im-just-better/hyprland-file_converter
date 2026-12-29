//! What the program knows of a graphics card, whoever drives it: ncnn or our
//! own engine (`vulkan`), and the turn on the card that they share.

use nix::fcntl::{Flock, FlockArg};
use std::ffi::c_int;
use std::fs::{File, OpenOptions};
use std::path::Path;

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
    /// Our own engine (`vulkan`) can run on it. ncnn's list never says so.
    pub engine: bool,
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

/// Which of the cards to use, by its place in the list: the best by kind
/// (discrete, integrated, virtual), the first of them if there are several. A
/// card that several drivers show (AMD with RADV and AMDVLK installed) goes to
/// the best driver.
pub fn choose(cards: &[Candidate]) -> Option<usize> {
    let allowed = |card: &Candidate| card.kind != GpuKind::Processor || software_allowed();
    let rank = |card: &Candidate| match card.kind {
        GpuKind::Discrete => 0,
        GpuKind::Integrated => 1,
        GpuKind::Virtual => 2,
        GpuKind::Processor => 3,
    };
    let start = (0..cards.len())
        .filter(|index| allowed(&cards[*index]))
        .min_by_key(|index| (rank(&cards[*index]), *index))?;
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
pub fn order(cards: &[Candidate]) -> Vec<usize> {
    let Some(first) = choose(cards) else {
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

/// Waits for the turn on the graphics card among all the programs of the user.
/// `None` where the files cannot be had: the work goes on without. The kernel
/// frees the lock when we die.
pub fn lock_card() -> Option<Flock<File>> {
    // The tests must not wait for, or hold up, the user's own wheels.
    if cfg!(test) {
        return None;
    }
    lock_in(&crate::daemon::runtime_dir())
}

/// The turn on the card, only if nobody has it and nobody waits for it: for work
/// that is as good on the processor, like the card's video encoder, which must
/// not hold up an upscaling or take its turn.
pub fn try_lock_card() -> Option<Flock<File>> {
    if cfg!(test) {
        return None;
    }
    try_lock_in(&crate::daemon::runtime_dir())
}

fn try_lock_in(folder: &Path) -> Option<Flock<File>> {
    // Whoever waits holds the turnstile: do not go before them.
    let turnstile = try_lock_file(&folder.join("hyprland-converter.next"))?;
    let card = try_lock_file(&folder.join("hyprland-converter.card"));
    drop(turnstile);
    card
}

fn try_lock_file(path: &Path) -> Option<Flock<File>> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .ok()?;
    Flock::lock(file, FlockArg::LockExclusiveNonblock).ok()
}

/// `flock` wakes the one that waits, but the program that let go asks again
/// before the other is awake: a long video would starve a picture that the user
/// wants meanwhile. So there is a turnstile: whoever waits for the card holds the
/// second file, and the one that comes back has to queue for it. The card's file
/// is the same as before, so that an older program that still runs respects it.
fn lock_in(folder: &Path) -> Option<Flock<File>> {
    let turnstile = lock_file(&folder.join("hyprland-converter.next"));
    let card = lock_file(&folder.join("hyprland-converter.card"));
    drop(turnstile);
    card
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cards_are_tried_in_order() {
        let card = |kind, vendor, device, driver| Candidate {
            kind,
            vendor,
            device,
            driver,
        };
        let cards = [
            card(GpuKind::Integrated, 0x8086, 1, Driver::IntelMesa),
            card(GpuKind::Discrete, 0x1002, 2, Driver::Amdvlk),
            card(GpuKind::Discrete, 0x10de, 3, Driver::Nvidia),
            card(GpuKind::Discrete, 0x1002, 2, Driver::Radv),
            card(GpuKind::Virtual, 0x1af4, 4, Driver::Other(0)),
            card(GpuKind::Processor, 0x10005, 0, Driver::Llvmpipe),
        ];
        // The first discrete card is taken with its best driver first; then the
        // other cards, discrete before integrated before virtual; and last the
        // same card under its other driver.
        assert_eq!(order(&cards), [3, 2, 0, 4, 1]);
        // Without the AMD card the NVIDIA one is first, and an integrated card
        // that is listed before it does not matter.
        let without = [cards[0], cards[2], cards[4]];
        assert_eq!(order(&without), [1, 0, 2]);
        // A processor alone, or nothing, is no card.
        assert_eq!(order(&cards[5..]), Vec::<usize>::new());
        assert_eq!(order(&[]), Vec::<usize>::new());
    }

    #[test]
    fn the_card_is_used_by_one_program_at_a_time() {
        let dir = std::env::temp_dir().join(format!("gpu-lock-test-{}", std::process::id()));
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
    fn a_program_that_comes_back_queues_behind_the_one_that_waits() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let dir = std::env::temp_dir().join(format!("gpu-fair-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (turns, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
        let mut most = 0;
        std::thread::scope(|scope| {
            // A long video: the turn again and again, 2 ms each, nothing between.
            scope.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    let turn = lock_in(&dir);
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    drop(turn);
                    turns.fetch_add(1, Ordering::SeqCst);
                }
            });
            std::thread::sleep(std::time::Duration::from_millis(20));
            // A picture, which asks 20 times.
            for _ in 0..20 {
                let before = turns.load(Ordering::SeqCst);
                let turn = lock_in(&dir);
                most = most.max(turns.load(Ordering::SeqCst) - before);
                std::thread::sleep(std::time::Duration::from_millis(2));
                drop(turn);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            stop.store(true, Ordering::SeqCst);
        });
        assert!(
            most <= 3,
            "the video had {most} turns while the picture waited"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
