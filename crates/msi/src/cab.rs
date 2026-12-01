//! Minimal Microsoft Cabinet (MS-CAB) archive writer (`COMP_TYPE_NONE`).

use crate::error::Error;

const CFHEADER_SIZE: usize = 36;
const CFFOLDER_SIZE: usize = 8;
const CFDATA_BLOCK_SIZE: usize = 32_768;

pub(crate) struct CabFile<'a> {
    pub(crate) name: &'a str,
    pub(crate) data: &'a [u8],
}

/// Build an uncompressed MS-CAB archive containing `files` in order.
pub(crate) fn build(files: &[CabFile<'_>]) -> Result<Vec<u8>, Error> {
    let mut folder_data = Vec::new();
    let mut file_entries = Vec::new();

    for file in files {
        let uoff = u32::try_from(folder_data.len()).map_err(|_| Error::ArchiveTooLarge)?;
        let cb_file = u32::try_from(file.data.len()).map_err(|_| Error::ArchiveTooLarge)?;
        folder_data.extend_from_slice(file.data);

        // CFFILE (16 bytes + NUL-terminated name)
        file_entries.extend_from_slice(&cb_file.to_le_bytes());
        file_entries.extend_from_slice(&uoff.to_le_bytes());
        file_entries.extend_from_slice(&0u16.to_le_bytes()); // iFolder
        file_entries.extend_from_slice(&0x21u16.to_le_bytes()); // DOS date (1980-01-01)
        file_entries.extend_from_slice(&0u16.to_le_bytes()); // DOS time
        file_entries.extend_from_slice(&0x20u16.to_le_bytes()); // attribs = archive
        file_entries.extend_from_slice(file.name.as_bytes());
        file_entries.push(0);
    }

    let mut cfdata_bytes = Vec::new();
    let mut cfdata_count: u16 = 0;

    for chunk in folder_data.chunks(CFDATA_BLOCK_SIZE) {
        let cb_data = chunk.len() as u16;
        let mut header_tail = [0u8; 4];
        header_tail[0..2].copy_from_slice(&cb_data.to_le_bytes());
        header_tail[2..4].copy_from_slice(&cb_data.to_le_bytes());
        let csum = cab_checksum(&header_tail, cab_checksum(chunk, 0));

        cfdata_bytes.extend_from_slice(&csum.to_le_bytes());
        cfdata_bytes.extend_from_slice(&header_tail);
        cfdata_bytes.extend_from_slice(chunk);
        cfdata_count = cfdata_count.checked_add(1).ok_or(Error::ArchiveTooLarge)?;
    }

    let coff_files = (CFHEADER_SIZE + CFFOLDER_SIZE) as u32;
    let coff_cab_start = coff_files
        .checked_add(u32::try_from(file_entries.len()).map_err(|_| Error::ArchiveTooLarge)?)
        .ok_or(Error::ArchiveTooLarge)?;
    let cb_cabinet = coff_cab_start
        .checked_add(u32::try_from(cfdata_bytes.len()).map_err(|_| Error::ArchiveTooLarge)?)
        .ok_or(Error::ArchiveTooLarge)?;

    let mut out = Vec::with_capacity(cb_cabinet as usize);

    // CFHEADER (36 bytes)
    out.extend_from_slice(b"MSCF");
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved1
    out.extend_from_slice(&cb_cabinet.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved2
    out.extend_from_slice(&coff_files.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved3
    out.push(3); // versionMinor
    out.push(1); // versionMajor
    out.extend_from_slice(&1u16.to_le_bytes()); // cFolders
    out.extend_from_slice(&(files.len() as u16).to_le_bytes()); // cFiles
    out.extend_from_slice(&0u16.to_le_bytes()); // flags
    out.extend_from_slice(&0u16.to_le_bytes()); // setID
    out.extend_from_slice(&0u16.to_le_bytes()); // iCabinet

    // CFFOLDER (8 bytes)
    out.extend_from_slice(&coff_cab_start.to_le_bytes());
    out.extend_from_slice(&cfdata_count.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // COMP_TYPE_NONE

    out.extend_from_slice(&file_entries);
    out.extend_from_slice(&cfdata_bytes);

    Ok(out)
}

/// Standard MS-CAB `CSUMCompute` 32-bit XOR checksum.
pub(crate) fn cab_checksum(data: &[u8], mut seed: u32) -> u32 {
    let (chunks, rem) = data.as_chunks::<4>();
    for &chunk in chunks {
        seed ^= u32::from_le_bytes(chunk);
    }
    let mut tail = 0u32;
    for &b in rem {
        tail = (tail << 8) | u32::from(b);
    }
    seed ^ tail
}
