use snow_core::cpu_m68k::cpu::{Breakpoint, BusBreakpoint};
use snow_core::cpu_m68k::regs::RegisterFile;
use snow_core::mac::MacModel;

use crate::js_api::resources::{self, MemoryRegion, MemoryRegionKind};

pub struct ResourceObserver {
    pending: Vec<PendingLoad>,
    rom_base: u32,
    rom: Vec<u8>,
    original_rom: bool,
    check_load: u32,
}

impl ResourceObserver {
    pub fn new(model: MacModel, rom: Vec<u8>) -> Self {
        // ROM windows from compact::bus::region, portable::bus::region, and
        // macii::bus::amu_translate (which translates the 24-bit ROM window).
        let rom_base = match model {
            MacModel::Early128K
            | MacModel::Early512K
            | MacModel::Early512Ke
            | MacModel::Plus
            | MacModel::SE
            | MacModel::SeFdhd
            | MacModel::Classic => 0x0040_0000,
            MacModel::Portable => 0x0090_0000,
            _ => 0x0080_0000,
        };
        let original_rom = rom.len() == 64 * 1024;
        Self {
            pending: Vec::new(),
            rom_base,
            rom,
            original_rom,
            // 64K ROMs have a fixed CheckLoad execution address, later ones
            // populate it from ROM during boot.
            check_load: if original_rom { CHECK_LOAD_64K_ROM } else { 0 },
        }
    }

    pub fn breakpoints(&self) -> Vec<Breakpoint> {
        let mut breakpoints = Vec::new();
        if !self.original_rom {
            // Break after a vector write, before the guest can call its new target.
            for address in J_CHECK_LOAD..J_CHECK_LOAD + 4 {
                breakpoints.push(Breakpoint::Bus(BusBreakpoint::Write, address));
            }
        }
        if self.check_load != 0 {
            breakpoints.push(Breakpoint::Execution(self.check_load));
        }
        for load in &self.pending {
            let breakpoint = Breakpoint::Execution(load.return_pc);
            if !breakpoints.contains(&breakpoint) {
                breakpoints.push(breakpoint);
            }
        }
        breakpoints
    }

    pub fn observe(&mut self, regs: &RegisterFile, ram: &[u8], dirty_data: Vec<(u32, [u8; 4])>) {
        let mut overlay = UnsafeRamOverlay {
            ram,
            words: dirty_data,
        };
        overlay.swap_words();
        self.observe_ram(regs, overlay.ram);
    }

    fn observe_ram(&mut self, regs: &RegisterFile, ram: &[u8]) {
        if !self.original_rom {
            self.check_load = read_long(ram, J_CHECK_LOAD as usize).unwrap_or(0);
        }
        let sp = regs.read_a::<u32>(7);
        let pc = regs.pc;
        if let Some(index) = self
            .pending
            .iter()
            .rposition(|load| load.return_pc == pc && load.return_sp == sp)
        {
            self.pending.remove(index);
            // A0 holds the resource handle and A2 points to its ReferenceEntry.
            let (handle, reference) = (regs.a[0], regs.a[2]);
            self.report_load(ram, handle, reference);
        }
        if self.check_load != pc || pc == 0 {
            return;
        }
        // A newly pushed return PC can still be in the 68040 data cache.
        if let Some(return_pc) = read_long(ram, sp as usize) {
            if self.pending.len() == MAX_PENDING_LOADS {
                self.pending.remove(0);
                log::warn!("Too many pending resource loads; dropping the oldest observation");
            }
            // Wait for CheckLoad to return with the handle in A0 and the resource
            // bytes loaded and decompressed; neither is guaranteed at entry.
            self.pending.push(PendingLoad {
                return_pc,
                return_sp: sp.wrapping_add(4),
            });
        }
    }

    fn report_load(&self, ram: &[u8], handle: u32, reference: u32) {
        let is_32_bit =
            ram.get(MMU_32_BIT) == Some(&1) || read_long(ram, LO_3_BYTES) == Some(u32::MAX);
        let rom_base = if is_32_bit {
            ROM_BASE_32_BIT
        } else {
            self.rom_base
        };
        // The 24-bit address window can expose less RAM than is installed.
        let visible_ram = &ram[..ram.len().min(rom_base as usize)];
        let mut regions = vec![
            MemoryRegion::new(0, visible_ram, MemoryRegionKind::Ram),
            MemoryRegion::new(rom_base, &self.rom, MemoryRegionKind::Rom),
        ];
        if is_32_bit {
            // 32-bit Mac II ROM pointers can use either window.
            regions.push(MemoryRegion::new(
                ROM_MIRROR_BASE_32_BIT,
                &self.rom,
                MemoryRegionKind::Rom,
            ));
        }
        resources::loaded(&regions, handle, reference);
    }
}

struct PendingLoad {
    return_pc: u32,
    return_sp: u32,
}

// Avoid a full RAM copy at each breakpoint. This mutates a shared slice,
// violating Rust's aliasing contract even though RAM is restored on drop.
struct UnsafeRamOverlay<'a> {
    ram: &'a [u8],
    words: Vec<(u32, [u8; 4])>,
}

impl UnsafeRamOverlay<'_> {
    // The optimized observation test fails when this helper is inlined.
    #[allow(invalid_reference_casting)]
    #[inline(never)]
    fn swap_words(&mut self) {
        for (address, word) in &mut self.words {
            if let Some(bytes) = self
                .ram
                .get(*address as usize..)
                .and_then(|tail| tail.first_chunk::<4>())
            {
                let pointer = bytes.as_ptr().cast_mut().cast::<[u8; 4]>();
                unsafe {
                    let previous = pointer.read_unaligned();
                    pointer.write_unaligned(*word);
                    *word = previous;
                }
            }
        }
    }
}

impl Drop for UnsafeRamOverlay<'_> {
    fn drop(&mut self) {
        self.swap_words();
    }
}

fn read_long(ram: &[u8], address: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        ram.get(address..address.checked_add(4)?)?.try_into().ok()?,
    ))
}

// Classic Mac OS low-memory globals:
// JCheckLoad: Resource Manager's CheckLoad vector. Apple's Private.a defines it
// as (764 - 512) * 4 + OSTable, where OSTable is $0400.
const J_CHECK_LOAD: u32 = 0x07f0;
// Lo3Bytes (SysEqu.a): longword mask used to strip pointer attributes.
const LO_3_BYTES: usize = 0x031a;
// MMU32bit (SysEqu.a): byte indicating whether 32-bit addressing is active.
const MMU_32_BIT: usize = 0x0cb2;

// macii::bus::region maps ROM throughout $40000000-$4FFFFFFF; rom_read masks
// the address to the ROM's size, so both windows refer to the same bytes.
const ROM_BASE_32_BIT: u32 = 0x4000_0000;
const ROM_MIRROR_BASE_32_BIT: u32 = 0x4080_0000;
const MAX_PENDING_LOADS: usize = 4096;

// Both original 64K ROMs share this loader entry point:
// https://github.com/jonathanschilling/mac_rom/blob/master/maps/rom-mac_128k.lst.txt
const CHECK_LOAD_64K_ROM: u32 = 0x0040_dda0;
