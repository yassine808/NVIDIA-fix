use std::env;
use std::fs;
use std::io::Cursor;
use std::path::PathBuf;

fn main() {
    for file in [
        "build/icon.ico",
        "build/icon.png",
        "ui/index.html",
        "ui/bridge.js",
        "ui/renderer.js",
        "ui/styles.css",
        "ui/icon.png",
    ] {
        println!("cargo:rerun-if-changed={file}");
    }

    write_window_icon();

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    if env::var_os("CARGO_FEATURE_BUNDLE_FFMPEG").is_some() {
        bundle_ffmpeg();
    }

    compile_windows_resources();
}

fn write_window_icon() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("out dir"));
    let data = fs::read(manifest.join("build").join("icon.png")).expect("read build/icon.png");

    let mut decoder = png::Decoder::new(Cursor::new(data));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::ALPHA | png::Transformations::STRIP_16,
    );
    let mut reader = decoder.read_info().expect("decode build/icon.png");
    let buffer_size = reader
        .output_buffer_size()
        .expect("icon buffer size overflows");
    let mut buffer = vec![0u8; buffer_size];
    let info = reader.next_frame(&mut buffer).expect("read icon pixels");
    let pixels = &buffer[..info.buffer_size()];
    let rgba = to_rgba(info.color_type, info.bit_depth, pixels)
        .expect("build/icon.png must decode to 8-bit RGBA");

    let mut out = Vec::with_capacity(8 + rgba.len());
    out.extend_from_slice(&info.width.to_le_bytes());
    out.extend_from_slice(&info.height.to_le_bytes());
    out.extend_from_slice(&rgba);
    fs::write(out_dir.join("icon.rgba"), out).expect("write icon.rgba");
}

fn to_rgba(color: png::ColorType, depth: png::BitDepth, pixels: &[u8]) -> Option<Vec<u8>> {
    if depth != png::BitDepth::Eight {
        return None;
    }
    Some(match color {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => pixels
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => pixels
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[0], pixel[0], pixel[1]])
            .collect(),
        png::ColorType::Grayscale => pixels
            .iter()
            .flat_map(|&value| [value, value, value, 255])
            .collect(),
        png::ColorType::Indexed => return None,
    })
}

fn bundle_ffmpeg() {
    let ffmpeg = find_bundled_tool("ffmpeg", "NVIDIA_FIX_EMBED_FFMPEG", "FFMPEG_BINARY").expect(
        "bundle-ffmpeg needs ffmpeg.exe: put it in recovery/tools/ff/<build>/bin, \
             or set NVIDIA_FIX_EMBED_FFMPEG / FFMPEG_BINARY",
    );
    let ffprobe = find_bundled_tool("ffprobe", "NVIDIA_FIX_EMBED_FFPROBE", "FFPROBE_BINARY")
        .expect(
            "bundle-ffmpeg needs ffprobe.exe: put it in recovery/tools/ff/<build>/bin, \
             or set NVIDIA_FIX_EMBED_FFPROBE / FFPROBE_BINARY",
        );
    println!(
        "cargo:rustc-env=NVIDIA_FIX_EMBED_FFMPEG={}",
        ffmpeg.display()
    );
    println!(
        "cargo:rustc-env=NVIDIA_FIX_EMBED_FFPROBE={}",
        ffprobe.display()
    );
    println!("cargo:rerun-if-env-changed=NVIDIA_FIX_EMBED_FFMPEG");
    println!("cargo:rerun-if-env-changed=NVIDIA_FIX_EMBED_FFPROBE");
    println!("cargo:rerun-if-env-changed=FFMPEG_BINARY");
    println!("cargo:rerun-if-env-changed=FFPROBE_BINARY");
}

fn find_bundled_tool(name: &str, specific_env: &str, generic_env: &str) -> Option<PathBuf> {
    for key in [specific_env, generic_env] {
        if let Some(value) = env::var_os(key) {
            let path = PathBuf::from(value);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").ok()?);
    let ff_root = manifest.join("recovery").join("tools").join("ff");
    if let Ok(entries) = fs::read_dir(&ff_root) {
        let mut builds: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        builds.sort();
        for build in builds {
            let candidate = build.join("bin").join(format!("{name}.exe"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let exe = format!("{name}.exe");
    for dir in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        let candidate = dir.join(&exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn compile_windows_resources() {
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let mut resource = winresource::WindowsResource::new();
    resource.set_icon("build/icon.ico");
    resource.set("ProductName", "NVIDIA-Fix");
    resource.set("FileDescription", "NVIDIA-Fix");
    resource.set("CompanyName", "Yassine");
    resource.set("LegalCopyright", "Yassine");
    resource.set("OriginalFilename", "NVIDIA-Fix.exe");
    resource.set("InternalName", "NVIDIA-Fix");
    resource.set("ProductVersion", &version);
    resource.set("FileVersion", &version);
    resource
        .compile()
        .expect("failed to compile Windows resources");
}
