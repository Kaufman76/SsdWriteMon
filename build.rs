//! Embeds the app icon (from the artwork in res/), version information and
//! the Common Controls 6 manifest into the exe, and decodes the artwork for
//! the tray icon (src/icon.rs). The manifest uses resource id 2,
//! not the usual 1: MinGW links its own default manifest as id 1, and two
//! process manifests clash. The UI thread activates id 2 explicitly.

#[allow(dead_code)]
#[path = "src/iconfile.rs"]
mod iconfile;

use std::path::{Path, PathBuf};

/// Small sizes drawn separately, simplified: `res/chip <size>.png`.
const SMALL: [u32; 4] = [16, 20, 24, 32];
/// Larger sizes, scaled down from the 512 px master `res/chip.png`.
const LARGE: [u32; 4] = [48, 64, 128, 256];

fn main() {
    println!("cargo:rerun-if-changed=src/iconfile.rs");
    println!("cargo:rerun-if-changed=res/app.manifest");
    println!("cargo:rerun-if-changed=res/chip.png");
    for n in SMALL {
        println!("cargo:rerun-if-changed=res/chip {n}.png");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let master = load_png(&root.join("res/chip.png"), 512);
    let art: Vec<(u32, Vec<u8>)> = SMALL
        .iter()
        .map(|&n| (n, load_png(&root.join(format!("res/chip {n}.png")), n)))
        .chain(LARGE.iter().map(|&n| (n, iconfile::resample(&master, 512, n))))
        .collect();

    // Artwork for the tray icon (up to 64 px, its largest size), as raw RGBA.
    let mut table = String::from("pub const ART: &[(u32, &[u8])] = &[\n");
    for (n, px) in art.iter().filter(|(n, _)| *n <= 64) {
        let file = out.join(format!("icon_{n}.rgba"));
        std::fs::write(&file, px).unwrap();
        table += &format!("    ({n}, include_bytes!({:?})),\n", file.display().to_string());
    }
    table += "];\n";
    std::fs::write(out.join("icon_art.rs"), table).unwrap();

    // The .ico: every size.
    let ico = out.join("app.ico");
    std::fs::write(&ico, iconfile::ico(&art)).unwrap();
    let manifest = root.join("res/app.manifest");

    // Icon id 1 (Explorer, window); manifest type 24, id 2; version info,
    // whose description Windows shows in Task Manager and in installers'
    // "close these applications" prompts.
    let rc = out.join("app.rc");
    let quote = |p: &PathBuf| p.display().to_string().replace('\\', "/");
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let num: Vec<u16> = version
        .split(['.', '-', '+'])
        .take(3)
        .map(|p| p.parse().unwrap_or(0))
        .chain(std::iter::repeat(0))
        .take(4)
        .collect();
    let num = format!("{},{},{},{}", num[0], num[1], num[2], num[3]);
    std::fs::write(
        &rc,
        format!(
            r#"1 ICON "{ico}"
2 24 "{manifest}"
1 VERSIONINFO
FILEVERSION {num}
PRODUCTVERSION {num}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "SSD Write Monitor"
      VALUE "ProductName", "SSD Write Monitor"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version}"
      VALUE "InternalName", "ssd-writemon"
      VALUE "OriginalFilename", "ssd-writemon.exe"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
            ico = quote(&ico),
            manifest = quote(&manifest),
        ),
    )
    .unwrap();
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}

/// Decode a square PNG of `size`×`size` pixels to RGBA.
fn load_png(path: &Path, size: u32) -> Vec<u8> {
    let fail = |what: String| -> ! { panic!("{}: {what}", path.display()) };
    let bytes = std::fs::read(path).unwrap_or_else(|e| fail(e.to_string()));
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().unwrap_or_else(|e| fail(e.to_string()));
    let mut buf = vec![0; reader.output_buffer_size().unwrap_or_else(|| fail("image too large".into()))];
    let info = reader.next_frame(&mut buf).unwrap_or_else(|e| fail(e.to_string()));
    if info.width != size || info.height != size {
        fail(format!("expected {size}x{size} pixels, found {}x{}", info.width, info.height));
    }
    let px = &buf[..info.line_size * info.height as usize];
    match info.color_type {
        png::ColorType::Rgba => px.to_vec(),
        png::ColorType::Rgb => px.chunks(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => px.chunks(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        png::ColorType::Grayscale => px.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        other => fail(format!("unsupported colour type {other:?}")),
    }
}
