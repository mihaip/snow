use serde::Serialize;
use snow_core::cpu_m68k::disassembler::{Disassembler, DisassemblyEntry};
use snow_core::mac::traps::TRAPS;
use std::ffi::{c_char, CString};
use std::mem::MaybeUninit;

fn main() {}

/// Decode a linear range. Offsets and PC-relative targets share the caller's origin.
///
/// # Safety
/// The caller must keep `data` readable for `len` bytes during the call, then
/// release the returned JSON string with `free_disassembly`.
#[no_mangle]
pub unsafe extern "C" fn disassemble(data: *const u8, len: usize, mut offset: u32) -> *mut c_char {
    let mut bytes = unsafe { std::slice::from_raw_parts(data, len) };
    let mut rows = Vec::new();
    while !bytes.is_empty() {
        let row = instruction(bytes, offset).unwrap_or_else(|| data_row(bytes, offset));
        bytes = &bytes[row.length..];
        offset = offset.wrapping_add(row.length as u32);
        rows.push(row);
    }
    CString::new(serde_json::to_vec(&rows).unwrap())
        .unwrap()
        .into_raw()
}

/// # Safety
/// `json` must be an unchanged, unreleased pointer returned by `disassemble`.
#[no_mangle]
pub unsafe extern "C" fn free_disassembly(json: *mut c_char) {
    drop(unsafe { CString::from_raw(json) });
}

/// Return the row count and write each page's starting byte offset relative to data.
/// Only the first `row_count.div_ceil(rows_per_page)` offsets are initialized.
///
/// # Safety
/// `data` must be readable for `len` bytes and `rows_per_page` must be nonzero.
/// `offsets` must be aligned, disjoint from `data`, and writable for one u32
/// per possible page, allowing one row per word and one for a trailing byte.
#[no_mangle]
pub unsafe extern "C" fn index_disassembly(
    data: *const u8,
    len: usize,
    rows_per_page: usize,
    offsets: *mut MaybeUninit<u32>,
) -> usize {
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    let max_pages = len.div_ceil(WORD_BYTES).div_ceil(rows_per_page);
    let offsets = unsafe { std::slice::from_raw_parts_mut(offsets, max_pages) };

    // Snow formats text even when we only need the instruction length.
    // For opcodes with a fixed length, lengths[opcode] stores the instruction
    // length in bytes. Zero means no cached length.
    //
    // This cache gets a 96% hit rate on a large CODE resource
    // (Photoshop 3.0.5's CODE 25, 732K bytes / 233K instructions).
    let mut lengths = vec![0u8; 1 << u16::BITS];
    let mut pos = 0;
    let mut count = 0;
    for start in offsets {
        start.write(pos as u32);
        for _ in 0..rows_per_page {
            pos += row_length(&bytes[pos..], &mut lengths);
            count += 1;
            if pos == len {
                return count;
            }
        }
    }
    count
}

const WORD_BYTES: usize = 2;

/// Match the row boundaries of `instruction` and `data_row` exactly. A single
/// wrong length can shift the start of every subsequent page.
fn row_length(bytes: &[u8], lengths: &mut [u8]) -> usize {
    let [hi, lo, ..] = *bytes else {
        return 1;
    };
    let opcode = u16::from_be_bytes([hi, lo]);
    let cached = &mut lengths[usize::from(opcode)];
    if *cached != 0 {
        let length = usize::from(*cached);
        // A truncated instruction falls back to DC.W, even on a cache hit.
        return if length <= bytes.len() {
            length
        } else {
            WORD_BYTES
        };
    }
    // The PC only affects the displayed operands. Never cache a failed decode
    // since the same opcode with different extension words may be valid.
    let Some(entry) = decode(bytes, 0) else {
        return WORD_BYTES;
    };
    let length = entry.raw.len();
    // A successful single-word decode didn't consult any extension words.
    if length == WORD_BYTES || !may_depend_on_extension(opcode) {
        *cached = length as u8;
    }
    length
}

/// Keep this in sync with cases in Snow's `do_instr` and `ea_with_sz` where
/// an extension word's value affects the instruction's length or validity.
fn may_depend_on_extension(opcode: u16) -> bool {
    // Full indexed addressing can add displacements. Check the low six bits
    // for (An,Xn) or (PC,Xn) and MOVE's separate destination mode in bits 8–6.
    // Some opcodes use these bits for other purposes. A false positive just
    // costs another decode. M68000 Family Programmer's Reference Manual, §2
    // (Addressing Capabilities) and §4 (MOVE, MOVEC).
    let indexed_ea = matches!(opcode & 0x3f, 0x30..=0x37 | 0x3b);
    let indexed_move_dest = matches!(opcode >> 12, 1..=3) && (opcode >> 6) & 7 == 6;
    // MOVEC can reject an unknown control register. F-line coprocessor
    // instructions have their own extension formats.
    indexed_ea || indexed_move_dest || matches!(opcode, 0x4e7a | 0x4e7b | 0xf000..=0xffff)
}

#[derive(Serialize)]
struct Row {
    offset: u32,
    length: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    opcode: Option<u16>,
    mnemonic: String,
    operands: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trap: Option<Trap>,
}

#[derive(Serialize)]
struct Trap {
    name: &'static str,
    kind: TrapKind,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum TrapKind {
    Toolbox,
    Os,
}

fn decode(bytes: &[u8], offset: u32) -> Option<DisassemblyEntry> {
    // Snow's iterator can consume extension words before returning None. Restart
    // at each known boundary so a failed decode only costs one word of data.
    // Limit speculative reads to the capacity of Snow's DisassemblyEntry::raw.
    const RAW_CAPACITY: usize = 20;
    let mut input = bytes.iter().copied().take(RAW_CAPACITY);
    Disassembler::from(&mut input, offset)
        .next()
        .filter(|entry| !entry.str.starts_with("Cannot decode"))
}

fn instruction(bytes: &[u8], offset: u32) -> Option<Row> {
    let entry = decode(bytes, offset)?;
    let opcode = entry.opcode();
    let (mnemonic, operands) = entry.str.split_once(' ').unwrap_or((&entry.str, ""));
    Some(Row {
        offset,
        length: entry.raw.len(),
        opcode: Some(opcode),
        mnemonic: mnemonic.to_owned(),
        operands: operands.to_owned(),
        target: branch_target(opcode, operands),
        trap: if entry.is_linea() {
            lookup_trap(opcode)
        } else {
            None
        },
    })
}

// Snow already computes the destination for Bcc/BRA/BSR, DBcc and
// JMP/JSR (d16,PC). Other addressing modes may require live register values.
fn branch_target(opcode: u16, operands: &str) -> Option<u32> {
    let address = match opcode {
        0x6000..=0x6fff | 0x4efa | 0x4eba => operands,
        _ if opcode & 0xf0f8 == 0x50c8 => operands.split_once(',')?.1,
        _ => return None,
    };
    u32::from_str_radix(address.trim_start_matches('$'), 16).ok()
}

/// Code resources can contain inline data. If decoding fails, show one word
/// as a DC.W directive and retry at the next word boundary. Use DC.B for a
/// lone trailing byte.
fn data_row(bytes: &[u8], offset: u32) -> Row {
    let (mnemonic, operands) = if bytes.len() == 1 {
        ("DC.B", format!("${:02X}", bytes[0]))
    } else {
        ("DC.W", format!("${:02X}{:02X}", bytes[0], bytes[1]))
    };
    Row {
        offset,
        length: bytes.len().min(WORD_BYTES),
        opcode: None,
        mnemonic: mnemonic.to_owned(),
        operands,
        target: None,
        trap: None,
    }
}

fn lookup_trap(opcode: u16) -> Option<Trap> {
    // Inside Macintosh: Operating System Utilities, chapter 8,
    // "A-Line Instructions" and "The Auto-Pop Bit".
    const TOOLBOX_TRAP: u16 = 0x0800;
    const AUTO_POP: u16 = 0x0400;

    // Only Toolbox traps use bit 10 for auto-pop. OS flags can change the routine.
    let (word, kind) = if opcode & TOOLBOX_TRAP != 0 {
        (opcode & !AUTO_POP, TrapKind::Toolbox)
    } else {
        (opcode, TrapKind::Os)
    };
    // As in Snow's debugger, prefer the first name when aliases exist.
    TRAPS
        .iter()
        .find(|(op, _)| *op == word)
        .map(|&(_, name)| Trap { name, kind })
}
