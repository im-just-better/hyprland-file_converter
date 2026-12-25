//! What the program knows of a graphics card, whoever drives it: ncnn or our
//! own engine (`vulkan`).

use std::ffi::c_int;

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
    #[allow(dead_code)] // Read from the next step on.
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
        // ncnn's own choice, the second card, is taken with its best driver
        // first; then the other cards, discrete before integrated before
        // virtual; and last the same card under its other driver.
        assert_eq!(order(&cards, 1), [3, 2, 0, 4, 1]);
        assert_eq!(order(&cards, 2), [2, 3, 1, 0, 4]);
        // A processor as the default is passed over.
        assert_eq!(order(&cards, 5)[0], 3);
        assert_eq!(order(&cards[5..], 0), Vec::<usize>::new());
        assert_eq!(order(&[], 0), Vec::<usize>::new());
    }
}
