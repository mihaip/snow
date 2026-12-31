use serde::Serialize;
use snow_core::cpu_m68k::disassembler::{Disassembler, DisassemblyEntry};
use snow_core::mac::traps::TRAPS;
use std::ffi::{c_char, CString};

fn main() {}

/// Decode a linear range. Offsets and PC-relative targets share the caller's origin.
///
/// # Safety
/// `data` must be readable for `len` bytes and `entry_points` for
/// `entry_point_count` aligned u32 values (sorted byte positions relative to `data`).
/// Release the returned JSON string with `free_disassembly`.
#[no_mangle]
pub unsafe extern "C" fn disassemble(
    data: *const u8,
    len: usize,
    offset: u32,
    entry_points: *const u32,
    entry_point_count: usize,
) -> *mut c_char {
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    let mut entry_points = unsafe { std::slice::from_raw_parts(entry_points, entry_point_count) };
    let mut rows = Vec::new();
    let mut pos = 0;
    while pos < len {
        let input = instruction_input(bytes, pos, &mut entry_points);
        let address = offset.wrapping_add(pos as u32);
        let row = instruction(input, address).unwrap_or_else(|| data_row(input, address));
        pos += row.length;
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

/// Index page boundaries and direct branch references in one pass.
///
/// Returns a pointer to a packed `u32` array with the following layout.
///
/// 1. Row count, including data directives.
/// 2. Starting byte position of each page (`row_count.div_ceil(rows_per_page)` entries).
/// 3. Number of distinct branch targets.
/// 4. One zero-based row index per distinct branch target, in ascending order.
/// 5. Number of indexed branch instructions.
/// 6. Byte position of each indexed branch's destination. Branches to the
///    same destination repeat its position.
/// 7. Byte position of each branch instruction itself, in the same order.
///
/// Byte positions are zero-based from the start of `data`. The branch at
/// `sources[i]` jumps to `targets[i]`. Pairs are sorted by target and then by
/// source. Only targets at row boundaries within the input are included.
///
/// # Safety
/// `data` must be readable for `len` bytes and `rows_per_page` must be nonzero.
/// `entry_points` must be readable for `entry_point_count` aligned u32 values
/// (sorted byte positions relative to `data`).
/// Release the unchanged array exactly once with [`free_disassembly_index`].
#[no_mangle]
pub unsafe extern "C" fn index_disassembly(
    data: *const u8,
    len: usize,
    rows_per_page: usize,
    entry_points: *const u32,
    entry_point_count: usize,
) -> *mut u32 {
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    let mut entry_points = unsafe { std::slice::from_raw_parts(entry_points, entry_point_count) };
    let mut starts = vec![0u8; len.div_ceil(WORD_BYTES * 8)];
    let mut references = Vec::new();

    // The first word is private to free_disassembly_index. The caller's
    // view starts at the row count, which we fill in after the scan.
    let mut index = vec![0u32; 2];

    // Snow formats text even when we only need the instruction length.
    // For opcodes with a fixed length, lengths[opcode] stores the instruction
    // length in bytes. Zero means no cached length.
    //
    // This cache gets a 96% hit rate on a large CODE resource
    // (Photoshop 3.0.5's CODE 25, 732K bytes / 233K instructions).
    let mut lengths = vec![0u8; 1 << u16::BITS];
    let mut pos = 0;
    let mut count = 0;
    while pos < len {
        index.push(pos as u32);
        for _ in 0..rows_per_page {
            let input = instruction_input(bytes, pos, &mut entry_points);
            let length = row_length(input, &mut lengths);
            let word = pos / WORD_BYTES;
            starts[word / 8] |= 1 << (word % 8);
            if let Some(target) = branch_target(&bytes[pos..pos + length], pos as u32) {
                if (target as usize) < len && target.is_multiple_of(WORD_BYTES as u32) {
                    references.push((target, pos as u32));
                }
            }

            pos += length;
            count += 1;
            if pos == len {
                break;
            }
        }
    }

    index[1] = count;

    // Forward branches can land in the middle of a later instruction.
    // Once all boundaries are known, group valid references by destination,
    // then by source so the menu lists callers in resource order.
    references.retain(|&(target, _)| {
        let word = target as usize / WORD_BYTES;
        starts[word / 8] & (1 << (word % 8)) != 0
    });
    references.sort_unstable();

    let target_count_index = index.len();
    index.push(0);
    append_target_rows(&mut index, &starts, &references);
    index[target_count_index] = (index.len() - target_count_index - 1) as u32;

    // Two parallel arrays let the preview binary search the targets and
    // read the corresponding sources as a contiguous slice.
    index.reserve(1 + 2 * references.len());
    index.push(references.len() as u32);
    index.extend(references.iter().map(|&(target, _)| target));
    index.extend(references.iter().map(|&(_, source)| source));

    index[0] = index.len() as u32;
    Box::into_raw(index.into_boxed_slice())
        .cast::<u32>()
        .wrapping_add(1)
}

/// # Safety
/// `index` must be an unchanged, unreleased pointer returned by `index_disassembly`.
#[no_mangle]
pub unsafe extern "C" fn free_disassembly_index(index: *mut u32) {
    // Recover the original boxed slice, including its private length word.
    let allocation = unsafe { index.sub(1) };
    let len = unsafe { *allocation } as usize;
    let slice = std::ptr::slice_from_raw_parts_mut(allocation, len);
    drop(unsafe { Box::from_raw(slice) });
}

const WORD_BYTES: usize = 2;

/// Return the bytes from `pos` up to, but excluding, the next entry point.
/// The indexer and decoder must agree on where rows start, including the
/// first instruction of each known routine.
///
/// In one version of Apple's `.Display_Video_Apple_TFB` (DRVR 120), Snow
/// reads `0002 2448` at $2C as a single ORI.B. Stopping at Open ($2E)
/// gives us `DC.W $0002` followed by Open's first instruction, `MOVEA.L A0,A2`.
fn instruction_input<'a>(bytes: &'a [u8], pos: usize, entry_points: &mut &[u32]) -> &'a [u8] {
    while let Some((&entry_point, rest)) = entry_points.split_first() {
        if entry_point as usize > pos {
            // The first page reuses the whole segment's list of entry
            // points, so the next one may lie beyond the end of the page.
            return &bytes[pos..bytes.len().min(entry_point as usize)];
        }
        // Both scans move forward. Advance the caller's slice past entry
        // points we've reached, including one exactly at pos.
        *entry_points = rest;
    }
    &bytes[pos..]
}

/// Map sorted targets to row indices without decoding the instructions again.
/// Each set bit represents one row start, so the number of preceding set bits
/// is the zero-based row index.
fn append_target_rows(index: &mut Vec<u32>, starts: &[u8], references: &[(u32, u32)]) {
    let mut previous = None;
    let mut byte = 0;
    let mut row = 0;
    for &(target, _) in references {
        if previous == Some(target) {
            continue;
        }
        previous = Some(target);

        let word = target as usize / WORD_BYTES;
        while byte < word / 8 {
            row += starts[byte].count_ones();
            byte += 1;
        }
        // Only count bits strictly below the target in its own byte.
        let preceding = (1u8 << (word % 8)) - 1;
        index.push(row + (starts[byte] & preceding).count_ones());
    }
}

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
        target: branch_target(&entry.raw, offset),
        trap: if entry.is_linea() {
            lookup_trap(opcode)
        } else {
            None
        },
    })
}

/// Read the displacement directly so the index can find targets even when
/// a cached length lets us skip disassembly.
///
/// For Bcc/BRA/BSR, DBcc and JMP/JSR (d16,PC), the PC points just past the
/// opcode word. See M68000 Family Programmer's Reference Manual, §4.
fn branch_target(raw: &[u8], offset: u32) -> Option<u32> {
    let [hi, lo, ..] = *raw else {
        return None;
    };
    let opcode = u16::from_be_bytes([hi, lo]);
    let branch = (0x6000..=0x6fff).contains(&opcode);
    let dbcc = opcode & 0xf0f8 == 0x50c8;
    if !branch && !dbcc && !matches!(opcode, 0x4efa | 0x4eba) {
        return None;
    }

    let displacement = match *raw {
        [_, byte] if branch && !matches!(byte, 0 | 0xff) => i32::from(byte as i8),
        [_, _, a, b] => i32::from(i16::from_be_bytes([a, b])),
        [_, _, a, b, c, d] => i32::from_be_bytes([a, b, c, d]),
        // A missing extension word leaves just the opcode as a DC.W row.
        _ => return None,
    };
    Some(
        offset
            .wrapping_add(WORD_BYTES as u32)
            .wrapping_add_signed(displacement),
    )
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
