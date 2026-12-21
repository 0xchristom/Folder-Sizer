use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=../app/SizeShelf.manifest");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        icon();
        let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap())
            .join("../app/SizeShelf.manifest");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }
}

// Encode the SDK's .res format directly so MSVC builds need no external
// resource compiler. RT_GROUP_ICON contains references to RT_ICON entries.
fn icon() {
    fn resource(out: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(32u32.to_le_bytes());
        for v in [0xffff, kind, 0xffff, id, 0, 0, 0, 0, 0, 0, 0, 0] {
            out.extend(v.to_le_bytes());
        }
        out.extend(data);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
    }
    println!("cargo:rerun-if-changed=../assets/SizeShelf.ico");
    let ico = std::fs::read("../assets/SizeShelf.ico").unwrap();
    let mut group = ico[..6].to_vec();
    let mut res = vec![];
    resource(&mut res, 0, 0, &[]);
    for i in 0..u16::from_le_bytes([ico[4], ico[5]]) {
        let start = 6 + i as usize * 16;
        let item = &ico[start..start + 16];
        let offset = u32::from_le_bytes(item[12..].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(item[8..12].try_into().unwrap()) as usize;
        group.extend(&item[..12]);
        group.extend((i + 1).to_le_bytes());
        resource(&mut res, 3, i + 1, &ico[offset..offset + len]);
    }
    resource(&mut res, 14, 101, &group);
    let path = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("icon.res");
    std::fs::write(&path, res).unwrap();
    println!("cargo:rustc-link-arg-bins={}", path.display());
}
