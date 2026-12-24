use std::env;
use std::fs;
use std::path::PathBuf;

const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;
const LANG_EN_US: u32 = 0x0409;

const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
const IMAGE_REL_AMD64_ADDR32NB: u16 = 0x0003;
const IMAGE_SCN_CNT_INITIALIZED_DATA: u32 = 0x0000_0040;
const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
const IMAGE_SYM_CLASS_STATIC: u8 = 3;

struct IconEntry {
    width: u8,
    height: u8,
    color_count: u8,
    reserved: u8,
    planes: u16,
    bit_count: u16,
    bytes: Vec<u8>,
}

fn read_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn parse_ico(data: &[u8]) -> Vec<IconEntry> {
    assert!(data.len() >= 6, "ICO too small");
    let ico_type = read_u16(data, 2);
    assert_eq!(ico_type, 1, "expected ICO type 1");
    let count = read_u16(data, 4) as usize;
    assert!(count > 0, "ICO has no images");

    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let base = 6 + i * 16;
        let size = read_u32(data, base + 8) as usize;
        let offset = read_u32(data, base + 12) as usize;
        assert!(offset + size <= data.len(), "ICO image out of bounds");
        entries.push(IconEntry {
            width: data[base],
            height: data[base + 1],
            color_count: data[base + 2],
            reserved: data[base + 3],
            planes: read_u16(data, base + 4),
            bit_count: read_u16(data, base + 6),
            bytes: data[offset..offset + size].to_vec(),
        });
    }
    entries
}

fn push_dir_header(buf: &mut Vec<u8>, num_id_entries: u16) {
    buf.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    buf.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp
    buf.extend_from_slice(&0u16.to_le_bytes()); // MajorVersion
    buf.extend_from_slice(&0u16.to_le_bytes()); // MinorVersion
    buf.extend_from_slice(&0u16.to_le_bytes()); // NumberOfNamedEntries
    buf.extend_from_slice(&num_id_entries.to_le_bytes()); // NumberOfIdEntries
}

fn push_dir_entry(buf: &mut Vec<u8>, id: u32, offset: u32, is_subdir: bool) {
    buf.extend_from_slice(&id.to_le_bytes());
    let val = if is_subdir { offset | 0x8000_0000 } else { offset };
    buf.extend_from_slice(&val.to_le_bytes());
}

fn align8(buf: &mut Vec<u8>) {
    while buf.len() % 8 != 0 {
        buf.push(0);
    }
}

fn build_rsrc_coff(entries: &[IconEntry]) -> Vec<u8> {
    let n = entries.len();
    let total_resources = n + 1; // N RT_ICON + 1 RT_GROUP_ICON

    // Pre-compute exact directory layout offsets within .rsrc:
    // Root dir: 16 + 2 * 8 = 32
    let root_off = 0usize;
    let l2_icon_off = root_off + 16 + 2 * 8; // 32
    let l2_group_off = l2_icon_off + 16 + n * 8;
    let l3_icon_base = l2_group_off + 16 + 8;
    let l3_group_off = l3_icon_base + n * (16 + 8);
    let data_entry_base = l3_group_off + (16 + 8);

    let mut rsrc = Vec::new();
    let mut relocs: Vec<u32> = Vec::with_capacity(total_resources);

    // Level 1: Root (RT_ICON=3, RT_GROUP_ICON=14 — sorted ascending)
    push_dir_header(&mut rsrc, 2);
    push_dir_entry(&mut rsrc, RT_ICON, l2_icon_off as u32, true);
    push_dir_entry(&mut rsrc, RT_GROUP_ICON, l2_group_off as u32, true);

    // Level 2: RT_ICON entries (IDs 1..=N)
    assert_eq!(rsrc.len(), l2_icon_off);
    push_dir_header(&mut rsrc, n as u16);
    for i in 0..n {
        let l3_off = l3_icon_base + i * 24;
        push_dir_entry(&mut rsrc, (i + 1) as u32, l3_off as u32, true);
    }

    // Level 2: RT_GROUP_ICON entry (ID 1)
    assert_eq!(rsrc.len(), l2_group_off);
    push_dir_header(&mut rsrc, 1);
    push_dir_entry(&mut rsrc, 1, l3_group_off as u32, true);

    // Level 3: RT_ICON language dirs
    assert_eq!(rsrc.len(), l3_icon_base);
    for i in 0..n {
        push_dir_header(&mut rsrc, 1);
        let de_off = data_entry_base + i * 16;
        push_dir_entry(&mut rsrc, LANG_EN_US, de_off as u32, false);
    }

    // Level 3: RT_GROUP_ICON language dir
    assert_eq!(rsrc.len(), l3_group_off);
    push_dir_header(&mut rsrc, 1);
    let grp_de_off = data_entry_base + n * 16;
    push_dir_entry(&mut rsrc, LANG_EN_US, grp_de_off as u32, false);

    // Placeholder IMAGE_RESOURCE_DATA_ENTRY array (16 bytes each)
    assert_eq!(rsrc.len(), data_entry_base);
    let data_entries_start = rsrc.len();
    rsrc.resize(data_entries_start + total_resources * 16, 0);

    // Append raw icon image payloads (8-byte aligned) and patch data entries
    for (i, e) in entries.iter().enumerate() {
        align8(&mut rsrc);
        let payload_off = rsrc.len() as u32;
        rsrc.extend_from_slice(&e.bytes);

        let de_off = data_entries_start + i * 16;
        rsrc[de_off..de_off + 4].copy_from_slice(&payload_off.to_le_bytes());
        rsrc[de_off + 4..de_off + 8].copy_from_slice(&(e.bytes.len() as u32).to_le_bytes());
        relocs.push(de_off as u32);
    }

    // Build GRPICONDIR payload
    align8(&mut rsrc);
    let grp_off = rsrc.len() as u32;
    let mut grp = Vec::with_capacity(6 + n * 14);
    grp.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    grp.extend_from_slice(&1u16.to_le_bytes()); // idType = 1 (icon)
    grp.extend_from_slice(&(n as u16).to_le_bytes()); // idCount
    for (i, e) in entries.iter().enumerate() {
        grp.push(e.width);
        grp.push(e.height);
        grp.push(e.color_count);
        grp.push(e.reserved);
        grp.extend_from_slice(&e.planes.to_le_bytes());
        grp.extend_from_slice(&e.bit_count.to_le_bytes());
        grp.extend_from_slice(&(e.bytes.len() as u32).to_le_bytes());
        grp.extend_from_slice(&((i + 1) as u16).to_le_bytes()); // nId
    }
    let grp_len = grp.len() as u32;
    rsrc.extend_from_slice(&grp);

    let grp_de = data_entries_start + n * 16;
    rsrc[grp_de..grp_de + 4].copy_from_slice(&grp_off.to_le_bytes());
    rsrc[grp_de + 4..grp_de + 8].copy_from_slice(&grp_len.to_le_bytes());
    relocs.push(grp_de as u32);

    // Pad .rsrc section to 4 bytes
    while rsrc.len() % 4 != 0 {
        rsrc.push(0);
    }

    // Assemble COFF object
    let ptr_raw = 20u32 + 40u32;
    let ptr_reloc = ptr_raw + rsrc.len() as u32;
    let ptr_symtab = ptr_reloc + (relocs.len() * 10) as u32;

    let mut coff = Vec::with_capacity(ptr_symtab as usize + 18 + 4);

    // IMAGE_FILE_HEADER (20 bytes)
    coff.extend_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
    coff.extend_from_slice(&1u16.to_le_bytes()); // NumberOfSections
    coff.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp
    coff.extend_from_slice(&ptr_symtab.to_le_bytes());
    coff.extend_from_slice(&1u32.to_le_bytes()); // NumberOfSymbols
    coff.extend_from_slice(&0u16.to_le_bytes()); // SizeOfOptionalHeader
    coff.extend_from_slice(&0u16.to_le_bytes()); // Characteristics

    // IMAGE_SECTION_HEADER ".rsrc" (40 bytes)
    coff.extend_from_slice(b".rsrc\0\0\0");
    coff.extend_from_slice(&0u32.to_le_bytes()); // VirtualSize
    coff.extend_from_slice(&0u32.to_le_bytes()); // VirtualAddress
    coff.extend_from_slice(&(rsrc.len() as u32).to_le_bytes());
    coff.extend_from_slice(&ptr_raw.to_le_bytes());
    coff.extend_from_slice(&ptr_reloc.to_le_bytes());
    coff.extend_from_slice(&0u32.to_le_bytes()); // PointerToLinenumbers
    coff.extend_from_slice(&(relocs.len() as u16).to_le_bytes());
    coff.extend_from_slice(&0u16.to_le_bytes()); // NumberOfLinenumbers
    coff.extend_from_slice(
        &(IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ).to_le_bytes(),
    );

    // Section raw bytes
    coff.extend_from_slice(&rsrc);

    // Relocations (10 bytes each)
    for r_off in &relocs {
        coff.extend_from_slice(&r_off.to_le_bytes()); // VirtualAddress
        coff.extend_from_slice(&0u32.to_le_bytes()); // SymbolTableIndex = 0 (.rsrc)
        coff.extend_from_slice(&IMAGE_REL_AMD64_ADDR32NB.to_le_bytes());
    }

    // Symbol table: 1 section symbol ".rsrc" (18 bytes)
    coff.extend_from_slice(b".rsrc\0\0\0");
    coff.extend_from_slice(&0u32.to_le_bytes()); // Value
    coff.extend_from_slice(&1i16.to_le_bytes()); // SectionNumber (1-based)
    coff.extend_from_slice(&0u16.to_le_bytes()); // Type
    coff.push(IMAGE_SYM_CLASS_STATIC);
    coff.push(0); // NumberOfAuxSymbols

    // Empty string table (4 bytes)
    coff.extend_from_slice(&4u32.to_le_bytes());

    coff
}

fn main() {
    println!("cargo:rerun-if-changed=assets/tidecache.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico_path = manifest_dir.join("assets").join("tidecache.ico");
    let ico_bytes = fs::read(&ico_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {}", ico_path.display(), e));
    let entries = parse_ico(&ico_bytes);
    let coff = build_rsrc_coff(&entries);

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let obj_path = out_dir.join("tidecache_icon.o");
    fs::write(&obj_path, &coff)
        .unwrap_or_else(|e| panic!("failed to write {}: {}", obj_path.display(), e));

    println!("cargo:rustc-link-arg-bins={}", obj_path.display());
}
