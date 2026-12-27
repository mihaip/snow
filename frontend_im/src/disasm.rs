use serde::Serialize;
use snow_core::cpu_m68k::disassembler::Disassembler;
use snow_core::mac::traps::TRAPS;
use std::ffi::{c_char, CString};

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

fn instruction(bytes: &[u8], offset: u32) -> Option<Row> {
    // Snow's iterator can consume extension words before returning None. Restart
    // at each known boundary so a failed decode only costs one word of data.
    // Limit speculative reads to the capacity of Snow's DisassemblyEntry::raw.
    const RAW_CAPACITY: usize = 20;
    let mut input = bytes.iter().copied().take(RAW_CAPACITY);
    let entry = Disassembler::from(&mut input, offset).next()?;
    if entry.str.starts_with("Cannot decode") {
        return None;
    }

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
        length: bytes.len().min(2),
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
