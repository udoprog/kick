//! Minimal MS-CFB v3 (Compound File Binary) writer supporting regular streams,
//! mini-streams (< 4096 bytes), FAT, DIFAT chaining, and a balanced RB-tree directory.

use std::cmp::Ordering;
use std::io::Write;

use crate::error::Error;

const CFB_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
const SECTOR_SIZE: usize = 512;
const MINI_SECTOR_SIZE: usize = 64;
const MINI_STREAM_CUTOFF: usize = 4096;
const ENTRIES_PER_FAT: usize = SECTOR_SIZE / 4; // 128
const ENTRIES_PER_DIR_SECTOR: usize = SECTOR_SIZE / 128; // 4
const HEADER_DIFAT_COUNT: usize = 109;
const DIFAT_ENTRIES_PER_SECTOR: usize = ENTRIES_PER_FAT - 1; // 127

const MAXREGSECT: u32 = 0xFFFF_FFFA;
const DIFSECT: u32 = 0xFFFF_FFFC;
const FATSECT: u32 = 0xFFFF_FFFD;
const ENDOFCHAIN: u32 = 0xFFFF_FFFE;
const FREESECT: u32 = 0xFFFF_FFFF;
const NOSTREAM: u32 = 0xFFFF_FFFF;

/// MSI Installer CLSID (`000C1084-0000-0000-C000-000000000046`, mixed-endian).
pub(crate) const INSTALLER_CLSID: [u8; 16] = [
    0x84, 0x10, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

pub(crate) struct Stream {
    pub(crate) name: String,
    pub(crate) data: Vec<u8>,
}

struct DirNode {
    name_utf16: Vec<u16>,
    obj_type: u8,
    color: u8, // 0 = red, 1 = black
    left: u32,
    right: u32,
    child: u32,
    clsid: [u8; 16],
    start_sector: u32,
    size: u64,
}

fn cfb_name_cmp(a: &[u16], b: &[u16]) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| {
        for (&ca, &cb) in a.iter().zip(b.iter()) {
            let ua = char::from_u32(u32::from(ca)).map_or(ca, |c| c.to_ascii_uppercase() as u16);
            let ub = char::from_u32(u32::from(cb)).map_or(cb, |c| c.to_ascii_uppercase() as u16);
            match ua.cmp(&ub) {
                Ordering::Equal => continue,
                ord => return ord,
            }
        }
        Ordering::Equal
    })
}

/// Write a complete MS-CFB v3 container with `root_clsid` and flat root `streams`.
pub(crate) fn write_cfb(
    out: &mut impl Write,
    root_clsid: [u8; 16],
    mut streams: Vec<Stream>,
) -> Result<(), Error> {
    // Sort streams in MS-CFB directory order (UTF-16 length, then case-insensitive UTF-16).
    streams.sort_by(|a, b| {
        let au: Vec<u16> = a.name.encode_utf16().collect();
        let bu: Vec<u16> = b.name.encode_utf16().collect();
        cfb_name_cmp(&au, &bu)
    });

    // Build mini-stream & mini-FAT for streams < 4096 bytes.
    let mut mini_stream = Vec::new();
    let mut mini_fat: Vec<u32> = Vec::new();
    let mut regular_sectors: Vec<Vec<u8>> = Vec::new();
    let mut fat: Vec<u32> = Vec::new();

    let mut alloc_regular_chain = |data: &[u8]| -> u32 {
        if data.is_empty() {
            return ENDOFCHAIN;
        }
        let start = regular_sectors.len() as u32;
        let chunks: Vec<&[u8]> = data.chunks(SECTOR_SIZE).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let mut sector = vec![0u8; SECTOR_SIZE];
            sector[..chunk.len()].copy_from_slice(chunk);
            regular_sectors.push(sector);
            if i + 1 < chunks.len() {
                fat.push(start + i as u32 + 1);
            } else {
                fat.push(ENDOFCHAIN);
            }
        }
        start
    };

    let mut stream_locations: Vec<(u32, u64)> = Vec::with_capacity(streams.len());

    for stream in &streams {
        let len = stream.data.len();
        if len == 0 {
            stream_locations.push((ENDOFCHAIN, 0));
        } else if len < MINI_STREAM_CUTOFF {
            let start = mini_fat.len() as u32;
            let chunks: Vec<&[u8]> = stream.data.chunks(MINI_SECTOR_SIZE).collect();
            for (i, chunk) in chunks.iter().enumerate() {
                mini_stream.extend_from_slice(chunk);
                let pad = MINI_SECTOR_SIZE - chunk.len();
                mini_stream.resize(mini_stream.len() + pad, 0);
                if i + 1 < chunks.len() {
                    mini_fat.push(start + i as u32 + 1);
                } else {
                    mini_fat.push(ENDOFCHAIN);
                }
            }
            stream_locations.push((start, len as u64));
        } else {
            let start = alloc_regular_chain(&stream.data);
            stream_locations.push((start, len as u64));
        }
    }

    // Allocate mini-stream in regular sectors.
    let mini_stream_start = alloc_regular_chain(&mini_stream);
    let mini_stream_size = mini_stream.len() as u64;

    // Allocate mini-FAT sectors.
    let (mini_fat_start, mini_fat_sectors) = if mini_fat.is_empty() {
        (ENDOFCHAIN, 0u32)
    } else {
        let mut mini_fat_bytes = Vec::with_capacity(mini_fat.len() * 4);
        for &entry in &mini_fat {
            mini_fat_bytes.extend_from_slice(&entry.to_le_bytes());
        }
        let pad_entries = (ENTRIES_PER_FAT - (mini_fat.len() % ENTRIES_PER_FAT)) % ENTRIES_PER_FAT;
        for _ in 0..pad_entries {
            mini_fat_bytes.extend_from_slice(&FREESECT.to_le_bytes());
        }
        let count = (mini_fat_bytes.len() / SECTOR_SIZE) as u32;
        let start = alloc_regular_chain(&mini_fat_bytes);
        (start, count)
    };

    // Build directory nodes: index 0 = Root Entry, indices 1..=N = streams.
    let mut nodes: Vec<DirNode> = Vec::with_capacity(streams.len() + 1);
    nodes.push(DirNode {
        name_utf16: "Root Entry".encode_utf16().collect(),
        obj_type: 5, // Root Storage
        color: 1,    // Black
        left: NOSTREAM,
        right: NOSTREAM,
        child: NOSTREAM,
        clsid: root_clsid,
        start_sector: mini_stream_start,
        size: mini_stream_size,
    });

    for (stream, (start, size)) in streams.iter().zip(stream_locations) {
        nodes.push(DirNode {
            name_utf16: stream.name.encode_utf16().collect(),
            obj_type: 2, // Stream
            color: 1,
            left: NOSTREAM,
            right: NOSTREAM,
            child: NOSTREAM,
            clsid: [0u8; 16],
            start_sector: start,
            size,
        });
    }

    if !streams.is_empty() {
        let max_depth = usize::BITS - streams.len().leading_zeros();
        let root_child = build_rb_tree(&mut nodes, 1, streams.len(), 1, max_depth);
        nodes[0].child = root_child;
    }

    // Serialize directory sectors.
    let dir_sector_count = nodes.len().div_ceil(ENTRIES_PER_DIR_SECTOR);
    let mut dir_bytes = Vec::with_capacity(dir_sector_count * SECTOR_SIZE);
    for node in &nodes {
        write_dir_entry(&mut dir_bytes, node);
    }
    dir_bytes.resize(dir_sector_count * SECTOR_SIZE, 0);
    // Mark unused directory slots with NOSTREAM siblings/child.
    let rem_slots = dir_sector_count * ENTRIES_PER_DIR_SECTOR - nodes.len();
    for slot in 0..rem_slots {
        let base = (nodes.len() + slot) * 128;
        dir_bytes[base + 68..base + 72].copy_from_slice(&NOSTREAM.to_le_bytes());
        dir_bytes[base + 72..base + 76].copy_from_slice(&NOSTREAM.to_le_bytes());
        dir_bytes[base + 76..base + 80].copy_from_slice(&NOSTREAM.to_le_bytes());
    }
    let dir_start = alloc_regular_chain(&dir_bytes);

    // Solve fixed-point for number of FAT and DIFAT sectors.
    let data_sectors = regular_sectors.len();
    let mut fat_sector_count = 1usize;
    let mut difat_sector_count = 0usize;
    loop {
        let total = data_sectors + fat_sector_count + difat_sector_count;
        let needed_fat = total.div_ceil(ENTRIES_PER_FAT).max(1);
        let needed_difat = needed_fat
            .saturating_sub(HEADER_DIFAT_COUNT)
            .div_ceil(DIFAT_ENTRIES_PER_SECTOR);
        if needed_fat == fat_sector_count && needed_difat == difat_sector_count {
            break;
        }
        fat_sector_count = needed_fat;
        difat_sector_count = needed_difat;
    }

    let fat_start_sector = regular_sectors.len() as u32;
    fat.extend(std::iter::repeat_n(FATSECT, fat_sector_count));
    let difat_start_sector = if difat_sector_count > 0 {
        fat_start_sector + fat_sector_count as u32
    } else {
        ENDOFCHAIN
    };
    fat.extend(std::iter::repeat_n(DIFSECT, difat_sector_count));
    debug_assert!((fat.len() as u32) <= MAXREGSECT);

    // Pad FAT to full sector boundary.
    fat.resize(fat_sector_count * ENTRIES_PER_FAT, FREESECT);

    // Build 512-byte CFB header.
    let mut header = vec![0u8; SECTOR_SIZE];
    header[0..8].copy_from_slice(&CFB_MAGIC);
    // bytes 8..24: CLSID = 0
    header[24..26].copy_from_slice(&0x003Eu16.to_le_bytes()); // minor version
    header[26..28].copy_from_slice(&0x0003u16.to_le_bytes()); // major version = 3
    header[28..30].copy_from_slice(&0xFFFEu16.to_le_bytes()); // little-endian
    header[30..32].copy_from_slice(&9u16.to_le_bytes()); // sector shift = 512
    header[32..34].copy_from_slice(&6u16.to_le_bytes()); // mini sector shift = 64
    // bytes 34..40: reserved = 0
    // bytes 40..44: num dir sectors = 0 (v3)
    header[44..48].copy_from_slice(&(fat_sector_count as u32).to_le_bytes());
    header[48..52].copy_from_slice(&dir_start.to_le_bytes());
    // bytes 52..56: transaction signature = 0
    header[56..60].copy_from_slice(&(MINI_STREAM_CUTOFF as u32).to_le_bytes());
    header[60..64].copy_from_slice(&mini_fat_start.to_le_bytes());
    header[64..68].copy_from_slice(&mini_fat_sectors.to_le_bytes());
    header[68..72].copy_from_slice(&difat_start_sector.to_le_bytes());
    header[72..76].copy_from_slice(&(difat_sector_count as u32).to_le_bytes());

    for i in 0..HEADER_DIFAT_COUNT {
        let val = if i < fat_sector_count {
            fat_start_sector + i as u32
        } else {
            FREESECT
        };
        let off = 76 + i * 4;
        header[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    // Write header, data sectors, FAT sectors, and DIFAT sectors.
    out.write_all(&header)?;
    for sector in &regular_sectors {
        out.write_all(sector)?;
    }
    for chunk in fat.as_chunks::<ENTRIES_PER_FAT>().0 {
        for &entry in chunk {
            out.write_all(&entry.to_le_bytes())?;
        }
    }
    for d in 0..difat_sector_count {
        let mut sector = Vec::with_capacity(SECTOR_SIZE);
        for slot in 0..DIFAT_ENTRIES_PER_SECTOR {
            let fat_idx = HEADER_DIFAT_COUNT + d * DIFAT_ENTRIES_PER_SECTOR + slot;
            let val = if fat_idx < fat_sector_count {
                fat_start_sector + fat_idx as u32
            } else {
                FREESECT
            };
            sector.extend_from_slice(&val.to_le_bytes());
        }
        let next = if d + 1 < difat_sector_count {
            difat_start_sector + d as u32 + 1
        } else {
            ENDOFCHAIN
        };
        sector.extend_from_slice(&next.to_le_bytes());
        out.write_all(&sector)?;
    }

    Ok(())
}

/// Build a valid balanced red-black tree over `nodes[lo..=hi]`, returning the subtree root index.
fn build_rb_tree(nodes: &mut [DirNode], lo: usize, hi: usize, depth: u32, max_depth: u32) -> u32 {
    let mid = lo + (hi - lo) / 2;
    let left = if mid > lo {
        build_rb_tree(nodes, lo, mid - 1, depth + 1, max_depth)
    } else {
        NOSTREAM
    };
    let right = if mid < hi {
        build_rb_tree(nodes, mid + 1, hi, depth + 1, max_depth)
    } else {
        NOSTREAM
    };

    // Color nodes at the deepest level red (except the root) so every root-to-leaf path
    // has the exact same black-height.
    nodes[mid].left = left;
    nodes[mid].right = right;
    nodes[mid].color = if depth > 1 && depth == max_depth {
        0
    } else {
        1
    };
    mid as u32
}

fn write_dir_entry(out: &mut Vec<u8>, node: &DirNode) {
    let start = out.len();
    // 64 bytes UTF-16LE name (max 31 chars + NUL)
    let name_len = node.name_utf16.len().min(31);
    for &unit in &node.name_utf16[..name_len] {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes()); // NUL terminator
    out.resize(start + 64, 0);

    let byte_len = ((name_len + 1) * 2) as u16;
    out.extend_from_slice(&byte_len.to_le_bytes()); // 64..66
    out.push(node.obj_type); // 66
    out.push(node.color); // 67
    out.extend_from_slice(&node.left.to_le_bytes()); // 68..72
    out.extend_from_slice(&node.right.to_le_bytes()); // 72..76
    out.extend_from_slice(&node.child.to_le_bytes()); // 76..80
    out.extend_from_slice(&node.clsid); // 80..96
    out.extend_from_slice(&0u32.to_le_bytes()); // 96..100 state bits
    out.extend_from_slice(&0u64.to_le_bytes()); // 100..108 creation time
    out.extend_from_slice(&0u64.to_le_bytes()); // 108..116 modified time
    out.extend_from_slice(&node.start_sector.to_le_bytes()); // 116..120
    out.extend_from_slice(&node.size.to_le_bytes()); // 120..128
    debug_assert_eq!(out.len() - start, 128);
}
