//! 把 `assets/app_icon.ico` 编译进 Windows PE 的 `.rsrc` 资源段（RT_ICON + RT_GROUP_ICON）。
//!
//! 直接生成 COFF `.o` 对象文件并传给链接器，不依赖外部 `windres` / `rc.exe`（本机 GNU 工具链未装 windres）。

use std::env;
use std::fs;
use std::path::PathBuf;

const IMAGE_REL_AMD64_ADDR32NB: u16 = 3;
const IMAGE_SYM_CLASS_STATIC: u8 = 3;

fn u16le(v: u16, out: &mut Vec<u8>) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn u32le(v: u32, out: &mut Vec<u8>) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn align4(v: usize) -> usize {
    (v + 3) & !3
}

struct IconEntry {
    width: u8,
    height: u8,
    color_count: u8,
    planes: u16,
    bit_count: u16,
    data: Vec<u8>,
}

fn build_rsrc_section(ico: &[u8]) -> (Vec<u8>, Vec<u32>) {
    assert!(ico.len() >= 6, "app_icon.ico too small");
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    assert!(count > 0 && ico.len() >= 6 + count * 16, "invalid ICO header");

    let mut icons = Vec::new();
    for i in 0..count {
        let off = 6 + i * 16;
        let width = ico[off];
        let height = ico[off + 1];
        let color_count = ico[off + 2];
        let planes = u16::from_le_bytes([ico[off + 4], ico[off + 5]]);
        let bit_count = u16::from_le_bytes([ico[off + 6], ico[off + 7]]);
        let size = u32::from_le_bytes([ico[off + 8], ico[off + 9], ico[off + 10], ico[off + 11]]) as usize;
        let data_off =
            u32::from_le_bytes([ico[off + 12], ico[off + 13], ico[off + 14], ico[off + 15]]) as usize;
        assert!(data_off + size <= ico.len(), "ICO entry {i} out of bounds");
        icons.push(IconEntry {
            width,
            height,
            color_count,
            planes,
            bit_count,
            data: ico[data_off..data_off + size].to_vec(),
        });
    }

    // RT_ICON (3) + RT_GROUP_ICON (14)
    let root_size = 16 + 2 * 8;
    let icon_dir_off = root_size;
    let icon_dir_size = 16 + count * 8;
    let group_dir_off = icon_dir_off + icon_dir_size;
    let group_dir_size = 16 + 8;

    let data_entries_off = group_dir_off + group_dir_size;
    // count 个 RT_ICON data entry + 1 个 RT_GROUP_ICON data entry
    let group_data_entry_off = data_entries_off + count * 16;

    let mut cursor = align4(group_data_entry_off + 16);
    let mut blob_offsets = Vec::new();
    for ic in &icons {
        blob_offsets.push(cursor);
        cursor = align4(cursor + ic.data.len());
    }

    // GRPICONDIR (6B) + count * GRPICONDIRENTRY (14B)
    let mut group_blob = Vec::with_capacity(6 + count * 14);
    u16le(0, &mut group_blob);
    u16le(1, &mut group_blob);
    u16le(count as u16, &mut group_blob);
    for (i, ic) in icons.iter().enumerate() {
        group_blob.push(ic.width);
        group_blob.push(ic.height);
        group_blob.push(ic.color_count);
        group_blob.push(0);
        u16le(ic.planes.max(1), &mut group_blob);
        u16le(ic.bit_count, &mut group_blob);
        u32le(ic.data.len() as u32, &mut group_blob);
        u16le((i + 1) as u16, &mut group_blob);
    }
    let group_blob_off = cursor;

    let total_len = align4(group_blob_off + group_blob.len());
    let mut rsrc = vec![0u8; total_len];
    let mut relocs = Vec::new();

    // Root directory header (16B)
    // NumberOfIdEntries at offset 14
    rsrc[14..16].copy_from_slice(&2u16.to_le_bytes());
    // Root entry 0: RT_ICON -> icon_dir_off
    rsrc[16..20].copy_from_slice(&3u32.to_le_bytes());
    rsrc[20..24].copy_from_slice(&(0x8000_0000u32 | icon_dir_off as u32).to_le_bytes());
    // Root entry 1: RT_GROUP_ICON -> group_dir_off
    rsrc[24..28].copy_from_slice(&14u32.to_le_bytes());
    rsrc[28..32].copy_from_slice(&(0x8000_0000u32 | group_dir_off as u32).to_le_bytes());

    // RT_ICON type directory
    rsrc[icon_dir_off + 14..icon_dir_off + 16].copy_from_slice(&(count as u16).to_le_bytes());
    for i in 0..count {
        let base = icon_dir_off + 16 + i * 8;
        let icon_id = (i + 1) as u32;
        let de_off = (data_entries_off + i * 16) as u32;
        rsrc[base..base + 4].copy_from_slice(&icon_id.to_le_bytes());
        rsrc[base + 4..base + 8].copy_from_slice(&de_off.to_le_bytes());

        let field_pos = data_entries_off + i * 16;
        rsrc[field_pos..field_pos + 4].copy_from_slice(&(blob_offsets[i] as u32).to_le_bytes());
        rsrc[field_pos + 4..field_pos + 8].copy_from_slice(&(icons[i].data.len() as u32).to_le_bytes());
        relocs.push(field_pos as u32);
        rsrc[blob_offsets[i]..blob_offsets[i] + icons[i].data.len()].copy_from_slice(&icons[i].data);
    }

    // RT_GROUP_ICON type directory
    rsrc[group_dir_off + 14..group_dir_off + 16].copy_from_slice(&1u16.to_le_bytes());
    rsrc[group_dir_off + 16..group_dir_off + 20].copy_from_slice(&1u32.to_le_bytes());
    rsrc[group_dir_off + 20..group_dir_off + 24]
        .copy_from_slice(&(group_data_entry_off as u32).to_le_bytes());

    // RT_GROUP_ICON data entry
    rsrc[group_data_entry_off..group_data_entry_off + 4]
        .copy_from_slice(&(group_blob_off as u32).to_le_bytes());
    rsrc[group_data_entry_off + 4..group_data_entry_off + 8]
        .copy_from_slice(&(group_blob.len() as u32).to_le_bytes());
    relocs.push(group_data_entry_off as u32);
    rsrc[group_blob_off..group_blob_off + group_blob.len()].copy_from_slice(&group_blob);

    (rsrc, relocs)
}

fn build_coff_object(rsrc: &[u8], relocs: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + rsrc.len() + relocs.len() * 10 + 64);
    // COFF file header (20B)
    u16le(0x8664, &mut out); // Machine = AMD64
    u16le(1, &mut out); // NumberOfSections = 1
    u32le(0, &mut out); // TimeDateStamp
    let sym_ptr_pos = out.len();
    u32le(0, &mut out); // PointerToSymbolTable (回填)
    let sym_count = 2u32; // 1 个 section symbol + 1 个 aux
    u32le(sym_count, &mut out);
    u16le(0, &mut out); // SizeOfOptionalHeader
    u16le(0, &mut out); // Characteristics

    // Section header (40B)
    out.extend_from_slice(b".rsrc\0\0\0");
    u32le(0, &mut out); // VirtualSize (object 内为 0)
    u32le(0, &mut out); // VirtualAddress
    u32le(rsrc.len() as u32, &mut out); // SizeOfRawData
    u32le(60, &mut out); // PointerToRawData
    u32le((60 + rsrc.len()) as u32, &mut out); // PointerToRelocations
    u32le(0, &mut out); // PointerToLinenumbers
    u16le(relocs.len() as u16, &mut out); // NumberOfRelocations
    u16le(0, &mut out); // NumberOfLinenumbers
    u32le(0x4030_0040, &mut out); // INITIALIZED_DATA | MEM_READ | ALIGN_4BYTES

    // Raw data + relocations
    out.extend_from_slice(rsrc);
    for &off in relocs {
        u32le(off, &mut out); // VirtualAddress（在 section 内的字段偏移）
        u32le(0, &mut out); // SymbolTableIndex = section symbol (0 号)
        u16le(IMAGE_REL_AMD64_ADDR32NB, &mut out);
    }

    // Symbol table
    let sym_table_off = out.len();
    out.extend_from_slice(b".rsrc\0\0\0"); // Name
    u32le(0, &mut out); // Value
    u16le(1, &mut out); // SectionNumber = 1
    u16le(0, &mut out); // Type
    out.push(IMAGE_SYM_CLASS_STATIC); // StorageClass = STATIC
    out.push(1); // NumberOfAuxSymbols = 1

    // Aux symbol：section 长度与重定位数
    u32le(rsrc.len() as u32, &mut out);
    u16le(relocs.len() as u16, &mut out);
    u16le(0, &mut out);
    u32le(0, &mut out);
    u16le(0, &mut out); // Number
    out.push(0); // Selection
    out.extend_from_slice(&[0u8; 3]); // Reserved

    assert_eq!(out.len() - sym_table_off, 36);

    // String table（无长符号名，仅 4B 长度）
    u32le(4, &mut out);

    out[sym_ptr_pos..sym_ptr_pos + 4].copy_from_slice(&(sym_table_off as u32).to_le_bytes());
    out
}

fn main() {
    println!("cargo:rerun-if-changed=../../assets/app_icon.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let ico_path = manifest.join("../../assets/app_icon.ico");
    let ico = fs::read(&ico_path).expect("read assets/app_icon.ico");
    let (rsrc, relocs) = build_rsrc_section(&ico);
    let obj = build_coff_object(&rsrc, &relocs);
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let obj_path = out_dir.join("flashcomp_icon.o");
    fs::write(&obj_path, obj).expect("write icon COFF object");
    println!("cargo:rustc-link-arg={}", obj_path.display());
}
