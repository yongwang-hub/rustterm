use std::path::{Path, PathBuf};
use std::process::Command;

include!("src/icon.rs");

/// 嵌入 exe 的图标所包含的尺寸（像素）。
const ICON_SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];

/// 托盘图标使用的像素尺寸。
const TRAY_ICON_SIZE: u32 = 32;

/// 窗口图标使用的像素尺寸。
const WINDOW_ICON_SIZE: u32 = 256;

fn main() {
    println!("cargo:rerun-if-changed=src/icon.rs");
    println!("cargo:rerun-if-changed=build.rs");

    slint_build::compile("ui/app.slint").expect("编译 Slint UI");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let tree = resvg::usvg::Tree::from_str(ICON_SVG, &resvg::usvg::Options::default())
        .expect("解析图标 SVG");

    std::fs::write(out_dir.join("rustterm.ico"), build_ico(&tree)).expect("生成 rustterm.ico");
    std::fs::write(
        out_dir.join(format!("icon-{TRAY_ICON_SIZE}.rgba")),
        render_rgba(&tree, TRAY_ICON_SIZE),
    )
    .expect("生成托盘图标");
    std::fs::write(
        out_dir.join(format!("icon-{WINDOW_ICON_SIZE}.rgba")),
        render_rgba(&tree, WINDOW_ICON_SIZE),
    )
    .expect("生成窗口图标");
    std::fs::write(
        out_dir.join(format!("icon-{WINDOW_ICON_SIZE}.png")),
        encode_png(&render_rgba(&tree, WINDOW_ICON_SIZE), WINDOW_ICON_SIZE),
    )
    .expect("生成图标 PNG");

    embed_icon(&out_dir);
}

/// 把 SVG 渲染成指定尺寸的直通 alpha RGBA 像素。
fn render_rgba(tree: &resvg::usvg::Tree, size: u32) -> Vec<u8> {
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size).expect("创建像素缓冲");
    let scale = size as f32 / tree.size().width();
    let transform = resvg::tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(tree, transform, &mut pixmap.as_mut());

    let mut output = Vec::with_capacity((size * size * 4) as usize);
    for pixel in pixmap.data().chunks_exact(4) {
        let alpha = pixel[3];
        if alpha == 0 {
            output.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        // tiny-skia 内部保存的是预乘 alpha，这里还原成直通 alpha。
        let unpremultiply = |value: u8| -> u8 {
            let scaled = u32::from(value) * 255 + u32::from(alpha) / 2;
            (scaled / u32::from(alpha)).min(255) as u8
        };
        output.extend_from_slice(&[
            unpremultiply(pixel[0]),
            unpremultiply(pixel[1]),
            unpremultiply(pixel[2]),
            alpha,
        ]);
    }
    output
}

/// 生成 Windows 使用的 .ico 文件。
///
/// 256×256 使用 PNG 压缩条目（Vista 之后的系统都支持，也是现代图标的标准做法），
/// 其余尺寸使用 32 位 DIB 条目，兼容性最好。
fn build_ico(tree: &resvg::usvg::Tree) -> Vec<u8> {
    let images: Vec<(u32, Vec<u8>)> = ICON_SIZES
        .iter()
        .map(|size| {
            let pixels = render_rgba(tree, *size);
            let data = if *size >= 256 {
                encode_png(&pixels, *size)
            } else {
                dib_from_rgba(&pixels, *size)
            };
            (*size, data)
        })
        .collect();

    let mut ico = Vec::new();
    ico.extend_from_slice(&0u16.to_le_bytes()); // 保留字段
    ico.extend_from_slice(&1u16.to_le_bytes()); // 类型：1 表示图标
    ico.extend_from_slice(&(images.len() as u16).to_le_bytes());

    let mut offset = 6 + 16 * images.len() as u32;
    for (size, data) in &images {
        ico.push(if *size >= 256 { 0 } else { *size as u8 });
        ico.push(if *size >= 256 { 0 } else { *size as u8 });
        ico.push(0); // 调色板颜色数
        ico.push(0); // 保留
        ico.extend_from_slice(&1u16.to_le_bytes()); // 颜色平面
        ico.extend_from_slice(&32u16.to_le_bytes()); // 每像素位数
        ico.extend_from_slice(&(data.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for (_, data) in images {
        ico.extend_from_slice(&data);
    }
    ico
}

/// 把直通 alpha 的 RGBA 像素编码成 PNG。
fn encode_png(rgba: &[u8], size: u32) -> Vec<u8> {
    let mut buffer = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut buffer, size, size);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("写入 PNG 头");
        writer.write_image_data(rgba).expect("写入 PNG 数据");
    }
    buffer
}

/// 把直通 alpha 的 RGBA 像素转成 ICO 内部使用的 DIB（自下而上 + AND 掩码）。
fn dib_from_rgba(rgba: &[u8], size: u32) -> Vec<u8> {
    let width = size as usize;
    let height = size as usize;
    let xor_size = width * height * 4;
    let mask_stride = width.div_ceil(32) * 4;
    let mask_size = mask_stride * height;

    let mut dib = Vec::with_capacity(40 + xor_size + mask_size);
    dib.extend_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER 大小
    dib.extend_from_slice(&(size as i32).to_le_bytes()); // 宽度
    dib.extend_from_slice(&((size as i32) * 2).to_le_bytes()); // 高度（图像 + 掩码）
    dib.extend_from_slice(&1u16.to_le_bytes()); // 颜色平面
    dib.extend_from_slice(&32u16.to_le_bytes()); // 每像素位数
    dib.extend_from_slice(&0u32.to_le_bytes()); // 压缩方式：BI_RGB
    dib.extend_from_slice(&(xor_size as u32).to_le_bytes()); // 图像数据大小
    dib.extend_from_slice(&0u32.to_le_bytes()); // 水平分辨率
    dib.extend_from_slice(&0u32.to_le_bytes()); // 垂直分辨率
    dib.extend_from_slice(&0u32.to_le_bytes()); // 调色板颜色数
    dib.extend_from_slice(&0u32.to_le_bytes()); // 重要颜色数

    for y in (0..height).rev() {
        for x in 0..width {
            let offset = (y * width + x) * 4;
            dib.extend_from_slice(&[
                rgba[offset + 2],
                rgba[offset + 1],
                rgba[offset],
                rgba[offset + 3],
            ]);
        }
    }
    // 32 位色时透明度由 alpha 通道表达，AND 掩码全部置零即可。
    dib.extend(std::iter::repeat_n(0u8, mask_size));
    dib
}

/// 把 .ico 编译成 Windows 资源并链接进 exe。
///
/// 找不到 rc.exe 时只告警不报错：窗口与托盘图标仍然可用，只是 exe 本身没有图标。
fn embed_icon(out_dir: &Path) {
    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=未找到 rc.exe，本次构建不会给 exe 嵌入图标（窗口与托盘图标不受影响）");
        return;
    };

    if std::fs::write(out_dir.join("rustterm.rc"), "1 ICON \"rustterm.ico\"\n").is_err() {
        println!("cargo:warning=无法写入资源脚本，exe 将不带图标");
        return;
    }

    let output = Command::new(&rc_exe)
        .current_dir(out_dir)
        .arg("/fo")
        .arg("rustterm.res")
        .arg("rustterm.rc")
        .output();

    match output {
        Ok(result) if result.status.success() => {
            let resource = out_dir.join("rustterm.res");
            println!("cargo:rustc-link-arg-bins={}", resource.display());
        }
        Ok(result) => {
            let message = format!(
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            println!(
                "cargo:warning=rc.exe 未能生成图标资源：{}",
                message.trim()
            );
        }
        Err(error) => {
            println!("cargo:warning=无法执行 rc.exe：{error}");
        }
    }
}

/// 寻找 Windows 资源编译器 rc.exe。
fn find_rc_exe() -> Option<PathBuf> {
    for key in ["RC_PATH", "WindowsSdkVerBinPath"] {
        if let Some(directory) = std::env::var_os(key) {
            let candidate = PathBuf::from(directory).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let roots = [
        PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin"),
        PathBuf::from(r"C:\Program Files\Windows Kits\10\bin"),
    ];
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        versions.sort();
        versions.reverse();
        for version in versions {
            for architecture in ["x64", "x86"] {
                let candidate = version.join(architecture).join("rc.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}
