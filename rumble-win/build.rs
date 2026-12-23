use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    // Embed the ComCtl v6 application manifest and the multi-resolution app
    // icon on MSVC builds so Windows draws themed controls and Explorer /
    // Taskbar / shortcuts display the Rumble icon.
    if target_os == "windows" && target_env == "msvc" {
        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());

        let manifest = manifest_dir.join("rumble-win.exe.manifest");
        println!("cargo:rerun-if-changed={}", manifest.display());
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest.display()
        );

        let ico_path = manifest_dir
            .join("..")
            .join("packaging")
            .join("windows")
            .join("rumble.ico");
        println!("cargo:rerun-if-changed={}", ico_path.display());
        let ico_bytes = fs::read(&ico_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", ico_path.display()));
        let res_bytes = compile_ico_to_res(&ico_bytes);

        let res_path = PathBuf::from(env::var("OUT_DIR").unwrap()).join("rumble-win.res");
        fs::write(&res_path, &res_bytes)
            .unwrap_or_else(|e| panic!("failed to write {}: {e}", res_path.display()));
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
    }
}

/// Compiles a standard Windows `.ico` file into a 32-bit Win32 `.res` binary
/// containing `RT_ICON` entries (IDs `1..=N`) and an `RT_GROUP_ICON` entry
/// (ID `1`), without requiring external tools or crates.
fn compile_ico_to_res(ico: &[u8]) -> Vec<u8> {
    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;
    const MEMORY_FLAGS: u16 = 0x1030; // MOVEABLE | PURE | DISCARDABLE
    const LANG_EN_US: u16 = 0x0409;

    assert!(ico.len() >= 6, "rumble.ico is truncated");
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let icon_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    assert!(
        reserved == 0 && icon_type == 1 && count > 0,
        "invalid ICO header"
    );

    let dir_end = 6 + (count as usize) * 16;
    assert!(ico.len() >= dir_end, "rumble.ico directory is truncated");

    let mut res = Vec::with_capacity(ico.len() + 512);

    // 32-byte empty resource header marking this as a 32-bit Win32 .res file.
    append_res_entry(&mut res, 0, 0, 0, 0, &[]);

    // Build RT_GROUP_ICON payload (6-byte GRPICONDIR + N * 14-byte GRPICONDIRENTRY)
    // while emitting each RT_ICON image payload.
    let mut group = Vec::with_capacity(6 + (count as usize) * 14);
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&count.to_le_bytes());

    for i in 0..(count as usize) {
        let entry = &ico[6 + i * 16..6 + (i + 1) * 16];
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        assert!(
            offset.checked_add(size).is_some_and(|end| end <= ico.len()),
            "rumble.ico entry {i} out of bounds"
        );
        let icon_id = (i + 1) as u16;
        append_res_entry(
            &mut res,
            RT_ICON,
            icon_id,
            MEMORY_FLAGS,
            LANG_EN_US,
            &ico[offset..offset + size],
        );

        group.extend_from_slice(&entry[0..12]);
        group.extend_from_slice(&icon_id.to_le_bytes());
    }

    append_res_entry(&mut res, RT_GROUP_ICON, 1, MEMORY_FLAGS, LANG_EN_US, &group);
    res
}

fn append_res_entry(
    out: &mut Vec<u8>,
    res_type: u16,
    res_id: u16,
    memory_flags: u16,
    lang_id: u16,
    data: &[u8],
) {
    // Numeric TYPE and NAME each occupy 4 bytes (0xFFFF + u16 ordinal), so the
    // header is always exactly 32 bytes (already DWORD-aligned).
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // TYPE prefix
    out.extend_from_slice(&res_type.to_le_bytes()); // TYPE ordinal
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // NAME prefix
    out.extend_from_slice(&res_id.to_le_bytes()); // NAME ordinal
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes()); // MemoryFlags
    out.extend_from_slice(&lang_id.to_le_bytes()); // LanguageId
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);

    // Pad payload to a 4-byte DWORD boundary.
    let pad = (4 - (data.len() % 4)) % 4;
    out.resize(out.len() + pad, 0);
}
