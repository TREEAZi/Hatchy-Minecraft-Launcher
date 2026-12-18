//! 纯 Rust 零 `unsafe` 实时 3D Minecraft 皮肤与披风软光栅渲染引擎。
//!
//! 特性：
//! - 完整 13 立方体（156 三角形）Minecraft 玩家 3D 骨架：头部 + 外扩帽层、躯干 + 外套层、
//!   双臂（支持 Classic 4px / Slim 3px）+ 双袖层、双腿 + 双裤腿层、肩枢轴 3D 披风；
//! - 兼容 `64×64` 新版皮肤、`64×32` 旧版皮肤（自动镜像四肢）及高清倍数皮肤；
//! - 透视投影 + 浮点 Z-Buffer + 透视校正 UV 最邻近采样（像素边缘锐利）+ 柔和三点漫反射光照 + 脚底投影阴影；
//! - 支持 360° 自由 Yaw/Pitch 旋转、缩放、待机呼吸 / 行走摆臂 / 静止三种动画模式与外层显隐开关。

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use image::imageops::FilterType;
use image::{ImageFormat, Rgba, RgbaImage};

use crate::error::{CoreError, Result};

/// Mojang Minecraft Services API 官方上传皮肤文件体积上限（24 KiB）。
pub const MOJANG_MAX_SKIN_BYTES: usize = 24 * 1024;
/// 本地待重编码 PNG 的安全读取上限（防止误选几十 MB 巨图耗尽内存）。
const MAX_INPUT_PNG_BYTES: usize = 512 * 1024;

/// 3D 预览角色手臂模型（与 `hatchy_storage::SkinModelVariant` 对齐，保持 core 零 storage 依赖）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkinVariant3d {
    #[default]
    Classic,
    Slim,
}

impl SkinVariant3d {
    pub const fn as_api_str(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Slim => "slim",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("slim") {
            Self::Slim
        } else {
            Self::Classic
        }
    }
}

/// 3D 皮肤舞台动画模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Skin3dAnimMode {
    /// 轻柔呼吸 + 微微摆臂 + 披风轻晃
    #[default]
    Idle,
    /// 经典 Minecraft 行走摆臂迈腿 + 披风随步频后飘
    Walk,
    /// 静止展示姿势（适合精细观察皮肤细节）
    Static,
}

/// 3D 预览背部装备形态（披风 / 鞘翅 / 隐藏）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackEquipmentMode {
    /// 传统 3D 披风形态
    #[default]
    Cape,
    /// Minecraft 鞘翅（Elytra）双翼形态（自动读取披风贴图的鞘翅 UV 区，无披风时回退经典灰鞘翅）
    Elytra,
    /// 隐藏背部装备，仅展示纯角色皮肤
    None,
}

/// 3D 皮肤渲染相机与姿态参数。
#[derive(Debug, Clone, Copy)]
pub struct Skin3dCamera {
    /// 水平旋转角（弧度，0 为正面朝向屏幕，PI 为背面看披风）
    pub yaw_rad: f32,
    /// 上下俯仰角（弧度，正值俯视，负值仰视）
    pub pitch_rad: f32,
    /// 缩放倍率（建议 0.65..=1.65）
    pub zoom: f32,
    /// 是否显示皮肤第二层（帽子/外套/袖子/裤腿）
    pub show_outer_layer: bool,
    /// 背部装备预览形态（披风 / 鞘翅 / 隐藏）
    pub back_mode: BackEquipmentMode,
    /// 角色动画模式
    pub anim_mode: Skin3dAnimMode,
    /// 动画累计时间（秒）
    pub anim_time_secs: f32,
}

impl Default for Skin3dCamera {
    fn default() -> Self {
        Self {
            // 默认微微侧身约 22°，立体感最佳
            yaw_rad: -0.38,
            pitch_rad: 0.14,
            zoom: 1.0,
            show_outer_layer: true,
            back_mode: BackEquipmentMode::Cape,
            anim_mode: Skin3dAnimMode::Idle,
            anim_time_secs: 0.0,
        }
    }
}

/// 预解码驻留内存的皮肤纹理（供实时 3D 渲染每帧零开销采样）。
#[derive(Debug, Clone)]
pub struct SkinTextureData {
    image: RgbaImage,
    is_legacy_64x32: bool,
    scale: u32,
}

impl SkinTextureData {
    /// 从 PNG 字节解码并校验皮肤纹理（支持 `64×64`、`64×32` 及高清整数倍皮肤）。
    pub fn from_png_bytes(bytes: &[u8]) -> Result<Self> {
        let image = image::load_from_memory(bytes)
            .map_err(|e| CoreError::Auth(format!("皮肤图像解码失败: {e}")))?
            .to_rgba8();
        let (w, h) = image.dimensions();
        if w < 64 || h < 32 || !w.is_multiple_of(64) {
            return Err(CoreError::Auth(format!(
                "皮肤尺寸不符合 Minecraft 规范（当前 {w}×{h}，应为 64×64 或 64×32）"
            )));
        }
        let scale = (w / 64).max(1);
        let is_legacy_64x32 = h == 32 * scale;
        if !is_legacy_64x32 && h != 64 * scale {
            return Err(CoreError::Auth(format!(
                "皮肤宽高比不符合 Minecraft 规范（当前 {w}×{h}，应为 1:1 或 2:1）"
            )));
        }
        Ok(Self {
            image,
            is_legacy_64x32,
            scale,
        })
    }

    /// 构造内置程序化默认预览皮肤（暖阳破壳鸡主题配色，供未登录或加载中占位展示）。
    pub fn default_hatchy_skin() -> Self {
        let mut img = RgbaImage::from_pixel(64, 64, Rgba([0, 0, 0, 0]));
        let fill = |im: &mut RgbaImage, x0: u32, y0: u32, w: u32, h: u32, c: Rgba<u8>| {
            for y in y0..(y0 + h) {
                for x in x0..(x0 + w) {
                    im.put_pixel(x, y, c);
                }
            }
        };
        let skin_tone = Rgba([244, 212, 168, 255]);
        let hair = Rgba([245, 196, 62, 255]);
        let shirt = Rgba([248, 240, 216, 255]);
        let shirt_accent = Rgba([242, 169, 44, 255]);
        let pants = Rgba([72, 86, 110, 255]);
        let shoe = Rgba([52, 58, 68, 255]);
        let eye = Rgba([38, 34, 30, 255]);
        let blush = Rgba([244, 152, 130, 255]);

        // 头部 6 面
        fill(&mut img, 0, 8, 32, 8, skin_tone);
        fill(&mut img, 8, 0, 16, 8, hair);
        // 头发顶与刘海
        fill(&mut img, 0, 8, 32, 2, hair);
        fill(&mut img, 24, 8, 8, 6, hair);
        // 眼睛与腮红（正面 8..16, 8..16）
        img.put_pixel(9, 12, eye);
        img.put_pixel(10, 12, eye);
        img.put_pixel(13, 12, eye);
        img.put_pixel(14, 12, eye);
        img.put_pixel(9, 13, blush);
        img.put_pixel(14, 13, blush);

        // 躯干
        fill(&mut img, 16, 16, 24, 16, shirt);
        fill(&mut img, 20, 20, 8, 3, shirt_accent);
        // 右臂 & 左臂
        fill(&mut img, 40, 16, 16, 16, shirt);
        fill(&mut img, 40, 26, 16, 6, skin_tone);
        fill(&mut img, 32, 48, 16, 16, shirt);
        fill(&mut img, 32, 58, 16, 6, skin_tone);
        // 右腿 & 左腿
        fill(&mut img, 0, 16, 16, 16, pants);
        fill(&mut img, 0, 29, 16, 3, shoe);
        fill(&mut img, 16, 48, 16, 16, pants);
        fill(&mut img, 16, 61, 16, 3, shoe);

        Self {
            image: img,
            is_legacy_64x32: false,
            scale: 1,
        }
    }

    #[inline]
    fn sample(&self, u: f32, v: f32) -> Rgba<u8> {
        let w = self.image.width();
        let h = self.image.height();
        let x = ((u.clamp(0.0, 0.9999) * w as f32) as u32).min(w - 1);
        let y = ((v.clamp(0.0, 0.9999) * h as f32) as u32).min(h - 1);
        *self.image.get_pixel(x, y)
    }

    pub fn dimensions(&self) -> (u32, u32) {
        self.image.dimensions()
    }

    /// 比较两份皮肤纹理在尺寸与逐像素 RGBA 上是否完全一致（忽略 PNG 压缩方式或元数据块差异）。
    pub fn pixels_equal(&self, other: &Self) -> bool {
        self.image.dimensions() == other.image.dimensions()
            && self.image.as_raw() == other.image.as_raw()
    }

    /// 将当前纹理编码为标准无元数据 PNG 字节（便于直接上传或缓存）。
    pub fn to_png_bytes(&self) -> Result<Vec<u8>> {
        let mut buf = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(self.image.clone())
            .write_to(&mut buf, ImageFormat::Png)
            .map_err(|e| CoreError::Auth(format!("皮肤 PNG 编码失败: {e}")))?;
        Ok(buf.into_inner())
    }
}

/// 预解码驻留内存的披风纹理。
#[derive(Debug, Clone)]
pub struct CapeTextureData {
    image: RgbaImage,
    scale: u32,
}

impl CapeTextureData {
    /// 从 Mojang 披风 PNG 字节解码（标准 `64×32` 或其整数倍高清披风）。
    pub fn from_png_bytes(bytes: &[u8]) -> Result<Self> {
        let image = image::load_from_memory(bytes)
            .map_err(|e| CoreError::Auth(format!("披风图像解码失败: {e}")))?
            .to_rgba8();
        let (w, h) = image.dimensions();
        if w < 64 || h < 32 {
            return Err(CoreError::Auth(format!("披风贴图尺寸异常 ({w}×{h})")));
        }
        let scale = (w / 64).max(1);
        Ok(Self { image, scale })
    }

    /// 检测该披风贴图的鞘翅区域（优先检查 Mojang 官方标准主翼区 `(36..46, 2..22)`，兼顾 `(24..34, 2..22)`）是否包含有效非透明像素。
    pub fn has_elytra_pixels(&self) -> bool {
        self.region_has_visible_pixels(36, 2, 10, 20)
            || self.region_has_visible_pixels(24, 2, 10, 20)
    }

    /// 检测该披风贴图的指定像素矩形（按 `scale` 倍数换算）是否包含有效非透明像素。
    fn region_has_visible_pixels(&self, rx: u32, ry: u32, rw: u32, rh: u32) -> bool {
        let s = self.scale;
        let x0 = rx * s;
        let y0 = ry * s;
        let x1 = ((rx + rw) * s).min(self.image.width());
        let y1 = ((ry + rh) * s).min(self.image.height());
        if x0 >= x1 || y0 >= y1 {
            return false;
        }
        for y in y0..y1 {
            for x in x0..x1 {
                if self.image.get_pixel(x, y)[3] > 0 {
                    return true;
                }
            }
        }
        false
    }

    /// 生成内置程序化原版经典灰鞘翅 `64×32` 贴图（按 Mojang 官方真实布局绘制在 `(36..46, 2..22)` 主翼区，供未佩戴披风时兜底预览）。
    pub fn default_elytra() -> Self {
        let mut img = RgbaImage::from_pixel(64, 32, Rgba([0, 0, 0, 0]));
        let border = Rgba([88, 88, 98, 255]);
        let mid_dark = Rgba([122, 122, 134, 255]);
        let mid = Rgba([152, 152, 164, 255]);
        let highlight = Rgba([180, 180, 192, 255]);

        // 主翼面 `(36..46, 2..22)`：lx = 0 为靠近脊柱中线的直边，lx = 9 为弧形外翼缘，与全部 Mojang 官方披风贴图布局完全一致
        for ly in 0u32..20 {
            for lx in 0u32..10 {
                // 还原官方 64×32 披风贴图右侧鞘翅轮廓：顶部外侧圆弧切角、底端脊柱侧微收
                let cut_top_outer = (ly == 0 && lx >= 6)
                    || (ly == 1 && lx >= 7)
                    || (ly == 2 && lx >= 8)
                    || (ly == 3 && lx >= 8)
                    || (ly == 4 && lx >= 9);
                let cut_bottom_inner = (ly >= 15 && lx == 0) || (ly >= 18 && lx == 1);
                if cut_top_outer || cut_bottom_inner {
                    continue;
                }
                let is_edge = lx == 0
                    || lx == 9
                    || ly == 0
                    || ly == 19
                    || (ly <= 4 && lx + 1 >= (6 + ly).min(10))
                    || (ly >= 15 && lx == 1)
                    || (ly >= 18 && lx == 2);
                let px = if is_edge {
                    border
                } else if lx >= 7 || ly >= 15 {
                    mid_dark
                } else if (2..=5).contains(&lx) && (4..=11).contains(&ly) {
                    highlight
                } else {
                    mid
                };
                img.put_pixel(36 + lx, 2 + ly, px);
            }
        }
        // 外弧侧厚度边 `(22..24, 2..22)` 与脊柱侧厚度边 `(34..36, 2..22)`
        for ly in 5u32..20 {
            img.put_pixel(22, 2 + ly, border);
            img.put_pixel(23, 2 + ly, mid_dark);
        }
        for ly in 0u32..15 {
            img.put_pixel(34, 2 + ly, border);
            img.put_pixel(35, 2 + ly, mid_dark);
        }
        // 顶边与底边厚度
        for lx in 0u32..6 {
            img.put_pixel(34 + lx, 0, border);
            img.put_pixel(34 + lx, 1, mid_dark);
        }

        Self {
            image: img,
            scale: 1,
        }
    }

    #[inline]
    fn sample(&self, u: f32, v: f32) -> Rgba<u8> {
        let w = self.image.width();
        let h = self.image.height();
        let x = ((u.clamp(0.0, 0.9999) * w as f32) as u32).min(w - 1);
        let y = ((v.clamp(0.0, 0.9999) * h as f32) as u32).min(h - 1);
        *self.image.get_pixel(x, y)
    }
}

/// 严格按 Mojang 官方规范校验并规范化待上传皮肤 PNG（必须为 `64×64` 或 `64×32` PNG 且 `≤ 24 KiB`）。
///
/// 若原始文件尺寸合规但因携带多余 EXIF/ICC 元数据导致体积超过 `24 KiB`，会自动无损重编码为纯净 sRGB PNG。
pub fn normalize_mojang_upload_skin_png(bytes: &[u8]) -> Result<(Vec<u8>, (u32, u32))> {
    const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || &bytes[..8] != PNG_MAGIC {
        return Err(CoreError::Auth("请选择合法的 PNG 格式皮肤图片".to_string()));
    }
    if bytes.len() > MAX_INPUT_PNG_BYTES {
        return Err(CoreError::Auth(
            "所选皮肤文件体积异常过大，请选择标准 64×64 或 64×32 的 Minecraft 皮肤 PNG".to_string(),
        ));
    }
    let decoded = image::load_from_memory_with_format(bytes, ImageFormat::Png)
        .map_err(|e| CoreError::Auth(format!("皮肤 PNG 解码失败: {e}")))?;
    let (w, h) = (decoded.width(), decoded.height());
    if w != 64 || (h != 64 && h != 32) {
        return Err(CoreError::Auth(format!(
            "Mojang 官方仅支持 64×64 或 64×32 像素皮肤（当前图片为 {w}×{h}）"
        )));
    }
    if bytes.len() <= MOJANG_MAX_SKIN_BYTES {
        return Ok((bytes.to_vec(), (w, h)));
    }

    // 剥离多余元数据块重新无损编码为纯净 RGBA8 PNG，满足 Mojang 24 KiB 官方限制
    let mut clean = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(decoded.to_rgba8())
        .write_to(&mut clean, ImageFormat::Png)
        .map_err(|e| CoreError::Auth(format!("皮肤 PNG 规范化编码失败: {e}")))?;
    let out = clean.into_inner();
    if out.len() > MOJANG_MAX_SKIN_BYTES {
        return Err(CoreError::Auth(format!(
            "皮肤 PNG 文件超过 Mojang 官方 24 KB 体积限制（当前约 {} KB）",
            out.len().div_ceil(1024)
        )));
    }
    Ok((out, (w, h)))
}

/// 严格按 Mojang 官方标准校验本地皮肤 PNG 文件（`64×64` 或 `64×32`，PNG 格式，`≤ 24 KiB`）。
pub fn validate_mojang_upload_skin_png(bytes: &[u8]) -> Result<(u32, u32)> {
    normalize_mojang_upload_skin_png(bytes).map(|(_, dims)| dims)
}

/// 确保本地默认皮肤文件夹中存在 Mojang 官方全部 9 款默认皮肤 PNG（Steve / Alex / Noor / Sunny / Ari / Zuri / Makena / Kai / Efe）。
///
/// 策略：
/// 1. 优先从本机已安装的 Minecraft `1.19.3+` 客户端 JAR 中提取 100% 原版官方 64×64 PNG；
/// 2. 若本机尚无对应客户端 JAR 或部分缺失，自动生成带各角色标志性配色的标准 `64×64` PNG 兜底。
pub fn ensure_official_default_skins(defaults_dir: &Path, client_jars: &[PathBuf]) {
    const KEYS: &[(&str, bool)] = &[
        ("steve", false),
        ("alex", true),
        ("noor", true),
        ("sunny", false),
        ("ari", false),
        ("zuri", false),
        ("makena", true),
        ("kai", false),
        ("efe", true),
    ];

    if std::fs::create_dir_all(defaults_dir).is_err() {
        return;
    }

    let marker = defaults_dir.join(".official_jar_extracted");
    let all_present = KEYS
        .iter()
        .all(|(k, _)| defaults_dir.join(format!("{k}.png")).is_file());
    if marker.is_file() && all_present {
        return;
    }

    // 1. 尝试从本机 Minecraft 客户端 JAR 提取 Mojang 原版 9 款官方皮肤
    let mut extracted_count = 0usize;
    if !marker.is_file() {
        for jar_path in client_jars {
            if !jar_path.is_file() {
                continue;
            }
            let Ok(file) = std::fs::File::open(jar_path) else {
                continue;
            };
            let Ok(mut archive) = zip::ZipArchive::new(file) else {
                continue;
            };
            let mut found_in_jar = 0usize;
            for &(key, prefer_slim) in KEYS {
                let primary = if prefer_slim {
                    format!("assets/minecraft/textures/entity/player/slim/{key}.png")
                } else {
                    format!("assets/minecraft/textures/entity/player/wide/{key}.png")
                };
                let fallback = if prefer_slim {
                    format!("assets/minecraft/textures/entity/player/wide/{key}.png")
                } else {
                    format!("assets/minecraft/textures/entity/player/slim/{key}.png")
                };
                let legacy = if key == "steve" {
                    Some("assets/minecraft/textures/entity/steve.png")
                } else if key == "alex" {
                    Some("assets/minecraft/textures/entity/alex.png")
                } else {
                    None
                };

                let mut entry_bytes = None;
                for candidate in [Some(primary.as_str()), Some(fallback.as_str()), legacy]
                    .into_iter()
                    .flatten()
                {
                    if let Ok(mut zf) = archive.by_name(candidate) {
                        let mut buf = Vec::new();
                        if zf.read_to_end(&mut buf).is_ok()
                            && validate_mojang_upload_skin_png(&buf).is_ok()
                        {
                            entry_bytes = Some(buf);
                            break;
                        }
                    }
                }
                if let Some(bytes) = entry_bytes {
                    let dest = defaults_dir.join(format!("{key}.png"));
                    if std::fs::write(&dest, &bytes).is_ok() {
                        found_in_jar += 1;
                    }
                }
            }
            if found_in_jar > extracted_count {
                extracted_count = found_in_jar;
            }
            if extracted_count == KEYS.len() {
                let _ = std::fs::write(&marker, b"ok");
                break;
            }
        }
    }

    // 2. 对尚未存在的默认皮肤写入精致内置 64×64 角色配色皮肤兜底
    for &(key, _) in KEYS {
        let dest = defaults_dir.join(format!("{key}.png"));
        if !dest.is_file()
            && let Ok(png) = generate_official_default_skin_png(key)
        {
            let _ = std::fs::write(&dest, png);
        }
    }
}

/// 生成指定官方默认角色的标志性 `64×64` 标准 PNG 皮肤（供无本地 MC 1.19.3+ JAR 时开箱兜底）。
pub fn generate_official_default_skin_png(key: &str) -> Result<Vec<u8>> {
    struct PaletteSpec {
        skin: [u8; 4],
        hair: [u8; 4],
        eye: [u8; 4],
        shirt: [u8; 4],
        accent: [u8; 4],
        pants: [u8; 4],
        shoe: [u8; 4],
        beard: Option<[u8; 4]>,
    }

    let p = match key {
        "steve" => PaletteSpec {
            skin: [198, 152, 114, 255],
            hair: [56, 38, 22, 255],
            eye: [66, 56, 136, 255],
            shirt: [18, 174, 174, 255],
            accent: [12, 146, 146, 255],
            pants: [62, 54, 134, 255],
            shoe: [96, 96, 96, 255],
            beard: Some([116, 78, 52, 255]),
        },
        "alex" => PaletteSpec {
            skin: [242, 200, 168, 255],
            hair: [204, 116, 48, 255],
            eye: [62, 128, 56, 255],
            shirt: [106, 152, 64, 255],
            accent: [132, 176, 86, 255],
            pants: [92, 68, 50, 255],
            shoe: [76, 76, 76, 255],
            beard: None,
        },
        "noor" => PaletteSpec {
            skin: [142, 92, 62, 255],
            hair: [44, 28, 20, 255],
            eye: [48, 34, 26, 255],
            shirt: [164, 46, 46, 255],
            accent: [64, 126, 76, 255],
            pants: [58, 66, 74, 255],
            shoe: [46, 38, 34, 255],
            beard: None,
        },
        "sunny" => PaletteSpec {
            skin: [232, 186, 144, 255],
            hair: [34, 30, 28, 255],
            eye: [52, 42, 34, 255],
            shirt: [56, 148, 86, 255],
            accent: [226, 188, 64, 255],
            pants: [54, 88, 152, 255],
            shoe: [86, 56, 42, 255],
            beard: None,
        },
        "ari" => PaletteSpec {
            skin: [224, 166, 126, 255],
            hair: [132, 76, 42, 255],
            eye: [58, 44, 32, 255],
            shirt: [204, 102, 48, 255],
            accent: [44, 146, 148, 255],
            pants: [64, 72, 66, 255],
            shoe: [96, 62, 44, 255],
            beard: None,
        },
        "zuri" => PaletteSpec {
            skin: [108, 68, 46, 255],
            hair: [30, 24, 22, 255],
            eye: [42, 30, 24, 255],
            shirt: [184, 52, 56, 255],
            accent: [234, 224, 204, 255],
            pants: [122, 98, 72, 255],
            shoe: [54, 48, 46, 255],
            beard: None,
        },
        "makena" => PaletteSpec {
            skin: [164, 108, 70, 255],
            hair: [42, 26, 18, 255],
            eye: [54, 36, 26, 255],
            shirt: [232, 184, 58, 255],
            accent: [186, 94, 52, 255],
            pants: [58, 76, 118, 255],
            shoe: [74, 52, 42, 255],
            beard: None,
        },
        "kai" => PaletteSpec {
            skin: [236, 198, 162, 255],
            hair: [62, 48, 38, 255],
            eye: [54, 62, 82, 255],
            shirt: [158, 86, 164, 255],
            accent: [236, 194, 88, 255],
            pants: [54, 62, 78, 255],
            shoe: [212, 212, 216, 255],
            beard: None,
        },
        _ => PaletteSpec {
            // Efe 及其他回退
            skin: [204, 152, 114, 255],
            hair: [112, 58, 142, 255],
            eye: [68, 48, 92, 255],
            shirt: [224, 212, 188, 255],
            accent: [126, 72, 162, 255],
            pants: [64, 56, 78, 255],
            shoe: [88, 56, 44, 255],
            beard: None,
        },
    };

    let mut img = RgbaImage::from_pixel(64, 64, Rgba([0, 0, 0, 0]));
    let fill = |im: &mut RgbaImage, x0: u32, y0: u32, w: u32, h: u32, c: [u8; 4]| {
        for y in y0..(y0 + h) {
            for x in x0..(x0 + w) {
                im.put_pixel(x, y, Rgba(c));
            }
        }
    };

    // 头部基础
    fill(&mut img, 0, 8, 32, 8, p.skin);
    fill(&mut img, 8, 0, 16, 8, p.hair);
    // 顶部发际与后脑勺头发
    fill(&mut img, 0, 8, 32, 2, p.hair);
    fill(&mut img, 24, 8, 8, 7, p.hair);
    // 眼睛（眼白 + 瞳孔）
    img.put_pixel(9, 12, Rgba([244, 244, 244, 255]));
    img.put_pixel(10, 12, Rgba(p.eye));
    img.put_pixel(13, 12, Rgba(p.eye));
    img.put_pixel(14, 12, Rgba([244, 244, 244, 255]));
    if let Some(beard) = p.beard {
        fill(&mut img, 10, 14, 4, 2, beard);
        img.put_pixel(10, 13, Rgba(beard));
        img.put_pixel(13, 13, Rgba(beard));
    } else {
        fill(&mut img, 11, 14, 2, 1, [168, 106, 88, 255]);
    }

    // 躯干（上衣 + 装饰色块）
    fill(&mut img, 16, 16, 24, 16, p.shirt);
    fill(&mut img, 20, 20, 8, 3, p.accent);
    // 右臂 & 左臂（袖子 + 手部肤色；Sunny 左臂带有金属义肢特征）
    fill(&mut img, 40, 16, 16, 16, p.shirt);
    fill(&mut img, 40, 25, 16, 7, p.skin);
    let left_arm_hand = if key == "sunny" {
        [156, 164, 174, 255]
    } else {
        p.skin
    };
    fill(&mut img, 32, 48, 16, 16, p.shirt);
    fill(&mut img, 32, 57, 16, 7, left_arm_hand);
    // 右腿 & 左腿
    fill(&mut img, 0, 16, 16, 16, p.pants);
    fill(&mut img, 0, 29, 16, 3, p.shoe);
    fill(&mut img, 16, 48, 16, 16, p.pants);
    fill(&mut img, 16, 61, 16, 3, p.shoe);

    let mut buf = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut buf, ImageFormat::Png)
        .map_err(|e| CoreError::Auth(format!("生成默认皮肤 PNG 失败: {e}")))?;
    Ok(buf.into_inner())
}

/// 将 Mojang `64×32`（或高清倍数）披风贴图的正面图案 `(1, 1, 10, 16)` 裁剪并最邻近放大为卡片预览 PNG。
pub fn render_cape_card_preview_png(cape_bytes: &[u8]) -> Result<Vec<u8>> {
    let cape = CapeTextureData::from_png_bytes(cape_bytes)?;
    let s = cape.scale;
    let cw = 10 * s;
    let ch = 16 * s;
    let mut crop = RgbaImage::new(cw, ch);
    for y in 0..ch {
        for x in 0..cw {
            let mut px = *cape.image.get_pixel(s + x, s + y);
            px[3] = 255;
            crop.put_pixel(x, y, px);
        }
    }
    let resized = image::imageops::resize(&crop, 80, 128, FilterType::Nearest);
    let mut buf = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(resized)
        .write_to(&mut buf, ImageFormat::Png)
        .map_err(|e| CoreError::Auth(format!("披风缩略图编码失败: {e}")))?;
    Ok(buf.into_inner())
}

// ============================================================================
// 轻量 3D 数学与透视软光栅化管线
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct Vec3 {
    x: f32,
    y: f32,
    z: f32,
}

impl Vec3 {
    const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z }
    }

    fn sub(self, o: Self) -> Self {
        Self::new(self.x - o.x, self.y - o.y, self.z - o.z)
    }

    fn add(self, o: Self) -> Self {
        Self::new(self.x + o.x, self.y + o.y, self.z + o.z)
    }

    fn dot(self, o: Self) -> f32 {
        self.x * o.x + self.y * o.y + self.z * o.z
    }

    fn cross(self, o: Self) -> Self {
        Self::new(
            self.y * o.z - self.z * o.y,
            self.z * o.x - self.x * o.z,
            self.x * o.y - self.y * o.x,
        )
    }

    fn normalize(self) -> Self {
        let len = (self.x * self.x + self.y * self.y + self.z * self.z).sqrt();
        if len > 1e-6 {
            Self::new(self.x / len, self.y / len, self.z / len)
        } else {
            Self::new(0.0, 0.0, 1.0)
        }
    }

    fn rot_x(self, rad: f32) -> Self {
        let (s, c) = rad.sin_cos();
        Self::new(self.x, self.y * c - self.z * s, self.y * s + self.z * c)
    }

    fn rot_y(self, rad: f32) -> Self {
        let (s, c) = rad.sin_cos();
        Self::new(self.x * c + self.z * s, self.y, -self.x * s + self.z * c)
    }

    fn rot_z(self, rad: f32) -> Self {
        let (s, c) = rad.sin_cos();
        Self::new(self.x * c - self.y * s, self.x * s + self.y * c, self.z)
    }
}

/// 部件局部关节变换（先绕局部枢轴旋转，再应用全局模型相机旋转）。
#[derive(Debug, Clone, Copy)]
struct PartTransform {
    pivot: Vec3,
    rot_x: f32,
    rot_y: f32,
    rot_z: f32,
    offset: Vec3,
}

impl PartTransform {
    const fn identity() -> Self {
        Self {
            pivot: Vec3::new(0.0, 0.0, 0.0),
            rot_x: 0.0,
            rot_y: 0.0,
            rot_z: 0.0,
            offset: Vec3::new(0.0, 0.0, 0.0),
        }
    }

    fn apply(self, p: Vec3) -> Vec3 {
        let mut local = p.sub(self.pivot);
        if self.rot_x.abs() > 1e-5 {
            local = local.rot_x(self.rot_x);
        }
        if self.rot_z.abs() > 1e-5 {
            local = local.rot_z(self.rot_z);
        }
        if self.rot_y.abs() > 1e-5 {
            local = local.rot_y(self.rot_y);
        }
        local.add(self.pivot).add(self.offset)
    }
}

#[derive(Debug, Clone, Copy)]
enum TextureSource {
    Skin,
    Cape,
}

#[derive(Debug, Clone, Copy)]
struct UvRect {
    u0: f32,
    v0: f32,
    u1: f32,
    v1: f32,
}

impl UvRect {
    fn from_px(x: f32, y: f32, w: f32, h: f32, tex_w: f32, tex_h: f32) -> Self {
        Self {
            u0: x / tex_w,
            v0: y / tex_h,
            u1: (x + w) / tex_w,
            v1: (y + h) / tex_h,
        }
    }

    fn flip_u(self) -> Self {
        Self {
            u0: self.u1,
            v0: self.v0,
            u1: self.u0,
            v1: self.v1,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BoxFaceUvs {
    front: UvRect,
    back: UvRect,
    right: UvRect,
    left: UvRect,
    top: UvRect,
    bottom: UvRect,
}

impl BoxFaceUvs {
    /// 按 Minecraft 标准立方体 UV 展开规则生成 6 个面的 UV 矩形。
    #[allow(clippy::too_many_arguments)]
    fn minecraft_standard(
        u: f32,
        v: f32,
        w: f32,
        h: f32,
        d: f32,
        tex_w: f32,
        tex_h: f32,
        mirror_x: bool,
    ) -> Self {
        let mut front = UvRect::from_px(u + d, v + d, w, h, tex_w, tex_h);
        let mut back = UvRect::from_px(u + d + w + d, v + d, w, h, tex_w, tex_h);
        let mut right = UvRect::from_px(u, v + d, d, h, tex_w, tex_h);
        let mut left = UvRect::from_px(u + d + w, v + d, d, h, tex_w, tex_h);
        let mut top = UvRect::from_px(u + d, v, w, d, tex_w, tex_h);
        let mut bottom = UvRect::from_px(u + d + w, v, w, d, tex_w, tex_h);

        if mirror_x {
            front = front.flip_u();
            back = back.flip_u();
            top = top.flip_u();
            bottom = bottom.flip_u();
            std::mem::swap(&mut right, &mut left);
            right = right.flip_u();
            left = left.flip_u();
        }

        Self {
            front,
            back,
            right,
            left,
            top,
            bottom,
        }
    }

    /// Mojang 标准 64×32 披风展开图（严格对应原版 `CapeLayer` 绕 Y 旋转 180° 后的六面映射）。
    fn minecraft_cape(tex_w: f32, tex_h: f32, scale: f32) -> Self {
        let s = scale;
        Self {
            // 面向玩家背后 (-Z) 显示披风正面主图案 `(1, 1, 10, 16)`
            back: UvRect::from_px(1.0 * s, 1.0 * s, 10.0 * s, 16.0 * s, tex_w, tex_h),
            // 贴近后背 (+Z) 显示内衬图案 `(12, 1, 10, 16)`
            front: UvRect::from_px(12.0 * s, 1.0 * s, 10.0 * s, 16.0 * s, tex_w, tex_h),
            // +X（从背后看为左侧边）对应列 0，-X（从背后看为右侧边）对应列 11
            left: UvRect::from_px(0.0 * s, 1.0 * s, 1.0 * s, 16.0 * s, tex_w, tex_h),
            right: UvRect::from_px(11.0 * s, 1.0 * s, 1.0 * s, 16.0 * s, tex_w, tex_h),
            // top/bottom 的 +X 在 u1，需水平翻转以与背面主图案严密对齐
            top: UvRect::from_px(1.0 * s, 0.0 * s, 10.0 * s, 1.0 * s, tex_w, tex_h).flip_u(),
            bottom: UvRect::from_px(11.0 * s, 0.0 * s, 10.0 * s, 1.0 * s, tex_w, tex_h).flip_u(),
        }
    }

    /// Mojang 标准 64×32 鞘翅（Elytra）展开图（严格对齐官方 `ElytraModel`: `texOffs(22, 0), size(10, 20, 2)`）。
    ///
    /// - 全部 Mojang 官方披风贴图的鞘翅主图案位于 `back` 区域 `(36..46, 2..22)`（其中 `x=36` 为脊柱直边，`x=45` 为弧形外翼缘）；
    /// - `is_left_wing = false` 为右翼（位于 `-X` 侧，`+X` 靠近脊柱，不翻转 `u`）；
    /// - `is_left_wing = true` 为左翼（位于 `+X` 侧，`-X` 靠近脊柱，水平镜像 `u`）。
    fn minecraft_elytra(
        tex_w: f32,
        tex_h: f32,
        scale: f32,
        is_left_wing: bool,
        use_back_region: bool,
    ) -> Self {
        let s = scale;
        let back_rect = UvRect::from_px(36.0 * s, 2.0 * s, 10.0 * s, 20.0 * s, tex_w, tex_h);
        let front_rect = UvRect::from_px(24.0 * s, 2.0 * s, 10.0 * s, 20.0 * s, tex_w, tex_h);
        // 兼容官方披风（主图在 36..46，24..34 全透明，遵循原版 armorCutoutNoCull 双面渲染避免重影）
        // 以及少数自定义贴图（主图画在 24..34）
        let (mut back, mut front) = if use_back_region {
            (back_rect, front_rect)
        } else {
            (front_rect.flip_u(), front_rect)
        };

        // 严格对齐 Mojang 官方 64×32 鞘翅展开（`top` 在 24..34 的右侧 u1 贴近脊柱，不可额外 flip_u）
        let mut right = UvRect::from_px(22.0 * s, 2.0 * s, 2.0 * s, 20.0 * s, tex_w, tex_h);
        let mut left = UvRect::from_px(34.0 * s, 2.0 * s, 2.0 * s, 20.0 * s, tex_w, tex_h);
        let mut top = UvRect::from_px(24.0 * s, 0.0 * s, 10.0 * s, 2.0 * s, tex_w, tex_h);
        let mut bottom = UvRect::from_px(34.0 * s, 0.0 * s, 10.0 * s, 2.0 * s, tex_w, tex_h);

        if is_left_wing {
            back = back.flip_u();
            front = front.flip_u();
            top = top.flip_u();
            bottom = bottom.flip_u();
            std::mem::swap(&mut right, &mut left);
            right = right.flip_u();
            left = left.flip_u();
        }

        Self {
            front,
            back,
            right,
            left,
            top,
            bottom,
        }
    }
}

struct Vertex3d {
    pos: Vec3,
    u: f32,
    v: f32,
}

struct ProjectedVertex {
    sx: f32,
    sy: f32,
    inv_w: f32,
    u_over_w: f32,
    v_over_w: f32,
}

struct RasterTarget {
    width: u32,
    height: u32,
    /// RGBA8 像素缓冲（调用方可按需原地转 BGRA 供 GPUI `RenderImage` 使用）
    pixels: Vec<u8>,
    zbuf: Vec<f32>,
}

impl RasterTarget {
    fn new(width: u32, height: u32) -> Self {
        let count = (width as usize) * (height as usize);
        Self {
            width,
            height,
            pixels: vec![0u8; count * 4],
            zbuf: vec![f32::INFINITY; count],
        }
    }

    /// 绘制脚底柔和椭圆阴影（让 3D 人物有稳固的舞台悬浮/落地感）。
    fn draw_ground_shadow(&mut self, cx: f32, cy: f32, rx: f32, ry: f32) {
        let min_x = ((cx - rx).floor() as i32).max(0) as u32;
        let max_x = ((cx + rx).ceil() as i32).min(self.width as i32 - 1) as u32;
        let min_y = ((cy - ry).floor() as i32).max(0) as u32;
        let max_y = ((cy + ry).ceil() as i32).min(self.height as i32 - 1) as u32;

        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let dx = (x as f32 + 0.5 - cx) / rx;
                let dy = (y as f32 + 0.5 - cy) / ry;
                let d2 = dx * dx + dy * dy;
                if d2 < 1.0 {
                    let falloff = (1.0 - d2).powf(1.8);
                    let a = (falloff * 42.0).round() as u8;
                    if a > 0 {
                        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
                        self.pixels[idx] = 18;
                        self.pixels[idx + 1] = 16;
                        self.pixels[idx + 2] = 14;
                        self.pixels[idx + 3] = a;
                    }
                }
            }
        }
    }
}

/// 将指定皮肤、可选披风与相机参数以 **2×2 SSAA 超采样抗锯齿** 光栅化为透明背景的高清 **RGBA8** 3D 渲染帧。
///
/// 内部以 `2×` 分辨率光栅化（保留 Minecraft 皮肤像素格子的锐利最近邻采样），再执行
/// Alpha 加权（Premultiplied-Alpha）2×2 盒式降采样，彻底消除斜边锯齿且杜绝透明边缘发黑。
pub fn render_skin_3d_rgba(
    width: u32,
    height: u32,
    skin: &SkinTextureData,
    cape: Option<&CapeTextureData>,
    variant: SkinVariant3d,
    camera: &Skin3dCamera,
) -> RgbaImage {
    let out_w = width.max(16);
    let out_h = height.max(16);
    let ss_w = out_w.saturating_mul(2);
    let ss_h = out_h.saturating_mul(2);
    let raw_hi = render_skin_3d_raw(ss_w, ss_h, skin, cape, variant, camera);
    let downsampled = downsample_2x2_alpha_weighted(&raw_hi, out_w, out_h);
    RgbaImage::from_raw(out_w, out_h, downsampled).unwrap_or_else(|| RgbaImage::new(out_w, out_h))
}

/// 在指定分辨率上执行单倍光栅化（返回紧凑 RGBA8 字节数组）。
fn render_skin_3d_raw(
    w: u32,
    h: u32,
    skin: &SkinTextureData,
    cape: Option<&CapeTextureData>,
    variant: SkinVariant3d,
    camera: &Skin3dCamera,
) -> Vec<u8> {
    let mut target = RasterTarget::new(w, h);

    let zoom = camera.zoom.clamp(0.65, 1.65);
    let pitch = camera.pitch_rad.clamp(-1.15, 1.15);
    let yaw = camera.yaw_rad;

    // 计算动画关节角度
    let t = camera.anim_time_secs;
    let (body_bob, head_yaw, head_pitch, arm_swing, arm_spread, leg_swing, cape_pitch) =
        match camera.anim_mode {
            // 原版 Minecraft 站立时披风自然倾角约为 6°（0.105 rad）
            Skin3dAnimMode::Static => (0.0, 0.0, 0.0, 0.0, 0.04, 0.0, 0.105),
            Skin3dAnimMode::Idle => (
                (t * 1.9).sin() * 0.18,
                (t * 0.85).sin() * 0.12,
                (t * 1.3).sin() * 0.04,
                (t * 1.9).sin() * 0.07,
                0.055 + (t * 1.9).cos() * 0.025,
                0.0,
                0.115 + (t * 1.9 + 0.6).sin() * 0.025,
            ),
            Skin3dAnimMode::Walk => {
                let phase = t * 5.2;
                let swing = phase.sin();
                (
                    (phase * 2.0).sin().abs() * 0.45,
                    (t * 1.2).sin() * 0.08,
                    0.03,
                    swing * 0.62,
                    0.04,
                    swing * 0.68,
                    0.28 + (phase * 2.0).sin() * 0.06,
                )
            }
        };

    // 先绘制脚底接触椭圆投影（不写深度缓冲，始终位于角色脚下）
    let shadow_cx = w as f32 * 0.5;
    let shadow_cy = h as f32 * (0.5 + 0.36 * zoom) + (pitch * 18.0 * zoom);
    target.draw_ground_shadow(shadow_cx, shadow_cy, 44.0 * zoom, 13.0 * zoom);

    let skin_w = skin.image.width() as f32;
    let skin_h = skin.image.height() as f32;
    let s = skin.scale as f32;
    let arm_w = match variant {
        SkinVariant3d::Classic => 4.0,
        SkinVariant3d::Slim => 3.0,
    };
    let arm_cx = 4.0 + arm_w * 0.5;

    let head_tf = PartTransform {
        pivot: Vec3::new(0.0, 8.0, 0.0),
        rot_x: head_pitch,
        rot_y: head_yaw,
        rot_z: 0.0,
        offset: Vec3::new(0.0, body_bob, 0.0),
    };
    let body_tf = PartTransform {
        offset: Vec3::new(0.0, body_bob, 0.0),
        ..PartTransform::identity()
    };
    let right_arm_tf = PartTransform {
        pivot: Vec3::new(-arm_cx, 6.0, 0.0),
        rot_x: arm_swing,
        rot_y: 0.0,
        rot_z: -arm_spread,
        offset: Vec3::new(0.0, body_bob, 0.0),
    };
    let left_arm_tf = PartTransform {
        pivot: Vec3::new(arm_cx, 6.0, 0.0),
        rot_x: -arm_swing,
        rot_y: 0.0,
        rot_z: arm_spread,
        offset: Vec3::new(0.0, body_bob, 0.0),
    };
    let right_leg_tf = PartTransform {
        pivot: Vec3::new(-2.0, -4.0, 0.0),
        rot_x: -leg_swing,
        rot_y: 0.0,
        rot_z: 0.0,
        offset: Vec3::new(0.0, body_bob, 0.0),
    };
    let left_leg_tf = PartTransform {
        pivot: Vec3::new(2.0, -4.0, 0.0),
        rot_x: leg_swing,
        rot_y: 0.0,
        rot_z: 0.0,
        offset: Vec3::new(0.0, body_bob, 0.0),
    };

    // 若切到鞘翅模式且当前无披风（或披风贴图鞘翅区为空），使用内置原版经典灰鞘翅兜底
    let fallback_elytra = (camera.back_mode == BackEquipmentMode::Elytra
        && !cape.is_some_and(|c| c.has_elytra_pixels()))
    .then(CapeTextureData::default_elytra);
    let effective_cape = match camera.back_mode {
        BackEquipmentMode::Cape => cape,
        BackEquipmentMode::Elytra => fallback_elytra.as_ref().or(cape),
        BackEquipmentMode::None => None,
    };

    // 1. 先绘制不透明内层身体部件（写深度，开启背面剔除）
    let mut draw_box = |center: Vec3,
                        size: Vec3,
                        tf: PartTransform,
                        uvs: BoxFaceUvs,
                        tex: TextureSource,
                        is_overlay: bool| {
        rasterize_box(
            &mut target,
            center,
            size,
            tf,
            uvs,
            tex,
            skin,
            effective_cape,
            yaw,
            pitch,
            zoom,
            is_overlay,
        );
    };

    // 头
    draw_box(
        Vec3::new(0.0, 12.0, 0.0),
        Vec3::new(8.0, 8.0, 8.0),
        head_tf,
        BoxFaceUvs::minecraft_standard(0.0, 0.0, 8.0 * s, 8.0 * s, 8.0 * s, skin_w, skin_h, false),
        TextureSource::Skin,
        false,
    );
    // 躯干
    draw_box(
        Vec3::new(0.0, 2.0, 0.0),
        Vec3::new(8.0, 12.0, 4.0),
        body_tf,
        BoxFaceUvs::minecraft_standard(
            16.0 * s,
            16.0 * s,
            8.0 * s,
            12.0 * s,
            4.0 * s,
            skin_w,
            skin_h,
            false,
        ),
        TextureSource::Skin,
        false,
    );
    // 右臂（画面左侧 -X）
    draw_box(
        Vec3::new(-arm_cx, 2.0, 0.0),
        Vec3::new(arm_w, 12.0, 4.0),
        right_arm_tf,
        BoxFaceUvs::minecraft_standard(
            40.0 * s,
            16.0 * s,
            arm_w * s,
            12.0 * s,
            4.0 * s,
            skin_w,
            skin_h,
            false,
        ),
        TextureSource::Skin,
        false,
    );
    // 左臂（画面右侧 +X；64×32 旧皮肤自动镜像复用右臂）
    let left_arm_uv = if skin.is_legacy_64x32 {
        BoxFaceUvs::minecraft_standard(
            40.0 * s,
            16.0 * s,
            arm_w * s,
            12.0 * s,
            4.0 * s,
            skin_w,
            skin_h,
            true,
        )
    } else {
        BoxFaceUvs::minecraft_standard(
            32.0 * s,
            48.0 * s,
            arm_w * s,
            12.0 * s,
            4.0 * s,
            skin_w,
            skin_h,
            false,
        )
    };
    draw_box(
        Vec3::new(arm_cx, 2.0, 0.0),
        Vec3::new(arm_w, 12.0, 4.0),
        left_arm_tf,
        left_arm_uv,
        TextureSource::Skin,
        false,
    );
    // 右腿（画面左侧 -X）
    draw_box(
        Vec3::new(-2.0, -10.0, 0.0),
        Vec3::new(4.0, 12.0, 4.0),
        right_leg_tf,
        BoxFaceUvs::minecraft_standard(
            0.0,
            16.0 * s,
            4.0 * s,
            12.0 * s,
            4.0 * s,
            skin_w,
            skin_h,
            false,
        ),
        TextureSource::Skin,
        false,
    );
    // 左腿（画面右侧 +X；64×32 旧皮肤自动镜像复用右腿）
    let left_leg_uv = if skin.is_legacy_64x32 {
        BoxFaceUvs::minecraft_standard(
            0.0,
            16.0 * s,
            4.0 * s,
            12.0 * s,
            4.0 * s,
            skin_w,
            skin_h,
            true,
        )
    } else {
        BoxFaceUvs::minecraft_standard(
            16.0 * s,
            48.0 * s,
            4.0 * s,
            12.0 * s,
            4.0 * s,
            skin_w,
            skin_h,
            false,
        )
    };
    draw_box(
        Vec3::new(2.0, -10.0, 0.0),
        Vec3::new(4.0, 12.0, 4.0),
        left_leg_tf,
        left_leg_uv,
        TextureSource::Skin,
        false,
    );

    // 2. 绘制背部装备：3D 披风 或 3D 鞘翅（Elytra），根据是否开启外层外套自动贴合肩背深度
    let back_attach_z = if camera.show_outer_layer && !skin.is_legacy_64x32 {
        -2.28
    } else {
        -2.02
    };
    match camera.back_mode {
        BackEquipmentMode::Cape => {
            if let Some(cape_tex) = effective_cape {
                let cw = cape_tex.image.width() as f32;
                let ch = cape_tex.image.height() as f32;
                let cs = cape_tex.scale as f32;
                // 严格对齐原版 Minecraft `CapeLayer`：顶部齐平肩线 y=8.0，紧贴后背垂落
                let cape_tf = PartTransform {
                    pivot: Vec3::new(0.0, 8.0, back_attach_z),
                    rot_x: cape_pitch,
                    rot_y: 0.0,
                    rot_z: 0.0,
                    offset: Vec3::new(0.0, body_bob, 0.0),
                };
                draw_box(
                    Vec3::new(0.0, 0.0, back_attach_z - 0.5),
                    Vec3::new(10.0, 16.0, 1.0),
                    cape_tf,
                    BoxFaceUvs::minecraft_cape(cw, ch, cs),
                    TextureSource::Cape,
                    false,
                );
            }
        }
        BackEquipmentMode::Elytra => {
            if let Some(elytra_tex) = effective_cape {
                let cw = elytra_tex.image.width() as f32;
                let ch = elytra_tex.image.height() as f32;
                let cs = elytra_tex.scale as f32;
                let use_back_region = elytra_tex.region_has_visible_pixels(36, 2, 10, 20);
                let (wing_pitch, wing_spread) = match camera.anim_mode {
                    Skin3dAnimMode::Static => (0.24, 0.12),
                    Skin3dAnimMode::Idle => (
                        0.24 + (t * 1.9 + 0.4).sin() * 0.025,
                        0.12 + (t * 1.9).sin() * 0.025,
                    ),
                    Skin3dAnimMode::Walk => (
                        0.34 + (t * 10.4).sin() * 0.05,
                        0.18 + (t * 5.2).sin().abs() * 0.06,
                    ),
                };

                // 左翼（+X 侧，从背面看在左侧）：脊柱顶角紧贴中线 (0, 8.0)，向下优雅微张
                let left_wing_tf = PartTransform {
                    pivot: Vec3::new(0.0, 8.0, back_attach_z),
                    rot_x: wing_pitch,
                    rot_y: 0.16,
                    rot_z: wing_spread,
                    offset: Vec3::new(0.0, body_bob, 0.0),
                };
                draw_box(
                    Vec3::new(5.0, -2.0, back_attach_z - 1.0),
                    Vec3::new(10.0, 20.0, 2.0),
                    left_wing_tf,
                    BoxFaceUvs::minecraft_elytra(cw, ch, cs, true, use_back_region),
                    TextureSource::Cape,
                    true,
                );

                // 右翼（-X 侧，从背面看在右侧）：与左翼完全镜像对称，Z 偏移 0.03 避免脊柱线 Z-fighting
                let right_wing_tf = PartTransform {
                    pivot: Vec3::new(0.0, 8.0, back_attach_z - 0.03),
                    rot_x: wing_pitch,
                    rot_y: -0.16,
                    rot_z: -wing_spread,
                    offset: Vec3::new(0.0, body_bob, 0.0),
                };
                draw_box(
                    Vec3::new(-5.0, -2.0, back_attach_z - 1.03),
                    Vec3::new(10.0, 20.0, 2.0),
                    right_wing_tf,
                    BoxFaceUvs::minecraft_elytra(cw, ch, cs, false, use_back_region),
                    TextureSource::Cape,
                    true,
                );
            }
        }
        BackEquipmentMode::None => {}
    }

    // 3. 绘制立体外层装扮（帽层 + 外套 + 双袖 + 双裤腿，支持开关显隐）
    if camera.show_outer_layer {
        // 帽层（64×64 与 64×32 均存在；过滤旧式纯色全不透明遮罩）
        if !skin_has_opaque_uniform_hat(skin) {
            draw_box(
                Vec3::new(0.0, 12.0, 0.0),
                Vec3::new(8.9, 8.9, 8.9),
                head_tf,
                BoxFaceUvs::minecraft_standard(
                    32.0 * s,
                    0.0,
                    8.0 * s,
                    8.0 * s,
                    8.0 * s,
                    skin_w,
                    skin_h,
                    false,
                ),
                TextureSource::Skin,
                true,
            );
        }

        if !skin.is_legacy_64x32 {
            // 外套
            draw_box(
                Vec3::new(0.0, 2.0, 0.0),
                Vec3::new(8.56, 12.56, 4.56),
                body_tf,
                BoxFaceUvs::minecraft_standard(
                    16.0 * s,
                    32.0 * s,
                    8.0 * s,
                    12.0 * s,
                    4.0 * s,
                    skin_w,
                    skin_h,
                    false,
                ),
                TextureSource::Skin,
                true,
            );
            // 右袖
            draw_box(
                Vec3::new(-arm_cx, 2.0, 0.0),
                Vec3::new(arm_w + 0.56, 12.56, 4.56),
                right_arm_tf,
                BoxFaceUvs::minecraft_standard(
                    40.0 * s,
                    32.0 * s,
                    arm_w * s,
                    12.0 * s,
                    4.0 * s,
                    skin_w,
                    skin_h,
                    false,
                ),
                TextureSource::Skin,
                true,
            );
            // 左袖
            draw_box(
                Vec3::new(arm_cx, 2.0, 0.0),
                Vec3::new(arm_w + 0.56, 12.56, 4.56),
                left_arm_tf,
                BoxFaceUvs::minecraft_standard(
                    48.0 * s,
                    48.0 * s,
                    arm_w * s,
                    12.0 * s,
                    4.0 * s,
                    skin_w,
                    skin_h,
                    false,
                ),
                TextureSource::Skin,
                true,
            );
            // 右裤腿
            draw_box(
                Vec3::new(-2.0, -10.0, 0.0),
                Vec3::new(4.56, 12.56, 4.56),
                right_leg_tf,
                BoxFaceUvs::minecraft_standard(
                    0.0,
                    32.0 * s,
                    4.0 * s,
                    12.0 * s,
                    4.0 * s,
                    skin_w,
                    skin_h,
                    false,
                ),
                TextureSource::Skin,
                true,
            );
            // 左裤腿
            draw_box(
                Vec3::new(2.0, -10.0, 0.0),
                Vec3::new(4.56, 12.56, 4.56),
                left_leg_tf,
                BoxFaceUvs::minecraft_standard(
                    0.0,
                    48.0 * s,
                    4.0 * s,
                    12.0 * s,
                    4.0 * s,
                    skin_w,
                    skin_h,
                    false,
                ),
                TextureSource::Skin,
                true,
            );
        }
    }

    target.pixels
}

/// 对 `2*out_w × 2*out_h` 的 RGBA8 超采样缓冲执行 **Alpha 加权 2×2 盒式降采样**。
///
/// 对每个 2×2 子像素块按透明度加权计算 RGB，再输出平均 Alpha，既平滑锯齿边缘又完全消除透明底黑边。
fn downsample_2x2_alpha_weighted(src: &[u8], out_w: u32, out_h: u32) -> Vec<u8> {
    let ow = out_w as usize;
    let oh = out_h as usize;
    let sw = ow * 2;
    let mut dst = vec![0u8; ow * oh * 4];

    for y in 0..oh {
        let sy0 = y * 2;
        let row0 = sy0 * sw;
        let row1 = (sy0 + 1) * sw;
        let dst_row = y * ow;

        for x in 0..ow {
            let sx0 = x * 2;
            let i00 = (row0 + sx0) * 4;
            let i10 = i00 + 4;
            let i01 = (row1 + sx0) * 4;
            let i11 = i01 + 4;

            let a00 = src[i00 + 3] as u32;
            let a10 = src[i10 + 3] as u32;
            let a01 = src[i01 + 3] as u32;
            let a11 = src[i11 + 3] as u32;
            let sum_a = a00 + a10 + a01 + a11;
            if sum_a == 0 {
                continue;
            }

            let sum_r = src[i00] as u32 * a00
                + src[i10] as u32 * a10
                + src[i01] as u32 * a01
                + src[i11] as u32 * a11;
            let sum_g = src[i00 + 1] as u32 * a00
                + src[i10 + 1] as u32 * a10
                + src[i01 + 1] as u32 * a01
                + src[i11 + 1] as u32 * a11;
            let sum_b = src[i00 + 2] as u32 * a00
                + src[i10 + 2] as u32 * a10
                + src[i01 + 2] as u32 * a01
                + src[i11 + 2] as u32 * a11;

            let d_idx = (dst_row + x) * 4;
            let half_a = sum_a / 2;
            dst[d_idx] = ((sum_r + half_a) / sum_a).min(255) as u8;
            dst[d_idx + 1] = ((sum_g + half_a) / sum_a).min(255) as u8;
            dst[d_idx + 2] = ((sum_b + half_a) / sum_a).min(255) as u8;
            dst[d_idx + 3] = ((sum_a + 2) / 4).min(255) as u8;
        }
    }

    dst
}

/// 将 RGBA8 图像原地转换为 GPUI `RenderImage` 所需的 BGRA8（并按 alpha 预乘/直通保持清晰边缘）。
pub fn convert_rgba_to_bgra_in_place(img: &mut RgbaImage) {
    for px in img.pixels_mut() {
        px.0.swap(0, 2);
    }
}

fn skin_has_opaque_uniform_hat(skin: &SkinTextureData) -> bool {
    let s = skin.scale;
    let first = *skin.image.get_pixel(40 * s, 8 * s);
    if first[3] != 255 {
        return false;
    }
    for y in (8 * s)..(16 * s) {
        for x in (40 * s)..(48 * s) {
            if *skin.image.get_pixel(x, y) != first {
                return false;
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn rasterize_box(
    target: &mut RasterTarget,
    center: Vec3,
    size: Vec3,
    tf: PartTransform,
    uvs: BoxFaceUvs,
    tex_source: TextureSource,
    skin: &SkinTextureData,
    cape: Option<&CapeTextureData>,
    cam_yaw: f32,
    cam_pitch: f32,
    zoom: f32,
    is_overlay: bool,
) {
    let hx = size.x * 0.5;
    let hy = size.y * 0.5;
    let hz = size.z * 0.5;

    let v000 = Vec3::new(center.x - hx, center.y - hy, center.z - hz);
    let v100 = Vec3::new(center.x + hx, center.y - hy, center.z - hz);
    let v110 = Vec3::new(center.x + hx, center.y + hy, center.z - hz);
    let v010 = Vec3::new(center.x - hx, center.y + hy, center.z - hz);

    let v001 = Vec3::new(center.x - hx, center.y - hy, center.z + hz);
    let v101 = Vec3::new(center.x + hx, center.y - hy, center.z + hz);
    let v111 = Vec3::new(center.x + hx, center.y + hy, center.z + hz);
    let v011 = Vec3::new(center.x - hx, center.y + hy, center.z + hz);

    // 6 个面（逆时针缠绕：正面朝外）
    let faces: [([Vec3; 4], UvRect); 6] = [
        // +Z 正面
        ([v011, v001, v101, v111], uvs.front),
        // -Z 背面
        ([v110, v100, v000, v010], uvs.back),
        // -X 玩家右侧
        ([v010, v000, v001, v011], uvs.right),
        // +X 玩家左侧
        ([v111, v101, v100, v110], uvs.left),
        // +Y 顶面
        ([v010, v011, v111, v110], uvs.top),
        // -Y 底面
        ([v001, v000, v100, v101], uvs.bottom),
    ];

    for (corners, uv) in faces {
        let q = [
            Vertex3d {
                pos: to_camera_space(tf.apply(corners[0]), cam_yaw, cam_pitch),
                u: uv.u0,
                v: uv.v0,
            },
            Vertex3d {
                pos: to_camera_space(tf.apply(corners[1]), cam_yaw, cam_pitch),
                u: uv.u0,
                v: uv.v1,
            },
            Vertex3d {
                pos: to_camera_space(tf.apply(corners[2]), cam_yaw, cam_pitch),
                u: uv.u1,
                v: uv.v1,
            },
            Vertex3d {
                pos: to_camera_space(tf.apply(corners[3]), cam_yaw, cam_pitch),
                u: uv.u1,
                v: uv.v0,
            },
        ];

        rasterize_triangle(
            target, &q[0], &q[1], &q[2], tex_source, skin, cape, zoom, is_overlay,
        );
        rasterize_triangle(
            target, &q[0], &q[2], &q[3], tex_source, skin, cape, zoom, is_overlay,
        );
    }
}

/// 将模型空间点变换到观察相机空间（相机位于 `(0, 0, +CAM_DIST)` 看向原点）。
#[inline]
fn to_camera_space(p: Vec3, yaw: f32, pitch: f32) -> Vec3 {
    p.rot_y(yaw).rot_x(pitch)
}

#[allow(clippy::too_many_arguments)]
fn rasterize_triangle(
    target: &mut RasterTarget,
    a: &Vertex3d,
    b: &Vertex3d,
    c: &Vertex3d,
    tex_source: TextureSource,
    skin: &SkinTextureData,
    cape: Option<&CapeTextureData>,
    zoom: f32,
    is_overlay: bool,
) {
    const CAM_DIST: f32 = 62.0;

    // 计算面法线用于背面剔除与柔和定向打光
    let e1 = b.pos.sub(a.pos);
    let e2 = c.pos.sub(a.pos);
    let normal = e1.cross(e2).normalize();
    let to_cam = Vec3::new(-a.pos.x, -a.pos.y, CAM_DIST - a.pos.z);
    let facing = normal.dot(to_cam);
    if !is_overlay && facing <= 0.0 {
        return;
    }

    // 柔和三点打光：环境光 + 右上前主光 + 左下柔和补光（保证立体层次清晰且暗部不发黑）
    let shade_normal = if facing < 0.0 {
        Vec3::new(-normal.x, -normal.y, -normal.z)
    } else {
        normal
    };
    let key_light = Vec3::new(0.42, 0.68, 0.60).normalize();
    let rim_light = Vec3::new(-0.55, -0.20, 0.45).normalize();
    let diffuse = shade_normal.dot(key_light).max(0.0);
    let rim = shade_normal.dot(rim_light).max(0.0);
    let light = (0.64 + 0.34 * diffuse + 0.10 * rim).clamp(0.58, 1.06);

    let focal = (target.height as f32) * 1.48 * zoom;
    let cx = target.width as f32 * 0.5;
    let cy = target.height as f32 * 0.5;

    let project = |v: &Vertex3d| -> Option<ProjectedVertex> {
        let depth = CAM_DIST - v.pos.z;
        if depth <= 1.0 {
            return None;
        }
        let inv_w = 1.0 / depth;
        Some(ProjectedVertex {
            sx: cx + v.pos.x * focal * inv_w,
            sy: cy - v.pos.y * focal * inv_w,
            inv_w,
            u_over_w: v.u * inv_w,
            v_over_w: v.v * inv_w,
        })
    };

    let (Some(p0), Some(p1), Some(p2)) = (project(a), project(b), project(c)) else {
        return;
    };

    let area = edge_fn(p0.sx, p0.sy, p1.sx, p1.sy, p2.sx, p2.sy);
    if area.abs() < 1e-4 {
        return;
    }
    let inv_area = 1.0 / area;

    let min_x = p0.sx.min(p1.sx).min(p2.sx).floor().max(0.0) as i32;
    let max_x = p0
        .sx
        .max(p1.sx)
        .max(p2.sx)
        .ceil()
        .min((target.width - 1) as f32) as i32;
    let min_y = p0.sy.min(p1.sy).min(p2.sy).floor().max(0.0) as i32;
    let max_y = p0
        .sy
        .max(p1.sy)
        .max(p2.sy)
        .ceil()
        .min((target.height - 1) as f32) as i32;

    // 增量式重心坐标步进系数（每像素仅 2 次加法，相比逐像素调用 edge_fn 提速约 3 倍）
    let dw0_dx = (p2.sy - p1.sy) * inv_area;
    let dw0_dy = (p1.sx - p2.sx) * inv_area;
    let dw1_dx = (p0.sy - p2.sy) * inv_area;
    let dw1_dy = (p2.sx - p0.sx) * inv_area;

    let start_px = min_x as f32 + 0.5;
    let start_py = min_y as f32 + 0.5;
    let mut row_w0 = edge_fn(p1.sx, p1.sy, p2.sx, p2.sy, start_px, start_py) * inv_area;
    let mut row_w1 = edge_fn(p2.sx, p2.sy, p0.sx, p0.sy, start_px, start_py) * inv_area;

    let w_usize = target.width as usize;
    for y in min_y..=max_y {
        let row_off = (y as usize) * w_usize;
        let mut w0 = row_w0;
        let mut w1 = row_w1;

        for x in min_x..=max_x {
            let w2 = 1.0 - w0 - w1;
            if w0 >= -1e-4 && w1 >= -1e-4 && w2 >= -1e-4 {
                let inv_w = w0 * p0.inv_w + w1 * p1.inv_w + w2 * p2.inv_w;
                if inv_w > 0.0 {
                    let depth = 1.0 / inv_w;
                    let z_idx = row_off + (x as usize);
                    // 外层微偏移避免 Z-Fighting
                    let test_depth = if is_overlay { depth - 0.02 } else { depth };
                    if test_depth < target.zbuf[z_idx] {
                        let u = (w0 * p0.u_over_w + w1 * p1.u_over_w + w2 * p2.u_over_w) * depth;
                        let v = (w0 * p0.v_over_w + w1 * p1.v_over_w + w2 * p2.v_over_w) * depth;

                        let sample = match tex_source {
                            TextureSource::Skin => Some(skin.sample(u, v)),
                            TextureSource::Cape => cape.map(|c_tex| c_tex.sample(u, v)),
                        };
                        if let Some(sample) = sample {
                            let alpha = if is_overlay { sample[3] } else { 255 };
                            if alpha >= 12 {
                                let lit_r = ((sample[0] as f32) * light).clamp(0.0, 255.0) as u8;
                                let lit_g = ((sample[1] as f32) * light).clamp(0.0, 255.0) as u8;
                                let lit_b = ((sample[2] as f32) * light).clamp(0.0, 255.0) as u8;

                                let p_idx = z_idx * 4;
                                if alpha == 255 {
                                    target.zbuf[z_idx] = test_depth;
                                    target.pixels[p_idx] = lit_r;
                                    target.pixels[p_idx + 1] = lit_g;
                                    target.pixels[p_idx + 2] = lit_b;
                                    target.pixels[p_idx + 3] = 255;
                                } else {
                                    // 标准 Porter-Duff src-over 混合，避免透明底上叠加半透明外层发黑
                                    let sa = alpha as f32 / 255.0;
                                    let da = target.pixels[p_idx + 3] as f32 / 255.0;
                                    let out_a = (sa + da * (1.0 - sa)).clamp(0.0, 1.0);
                                    if out_a > 1e-4 {
                                        let dst_w = da * (1.0 - sa);
                                        target.pixels[p_idx] = ((lit_r as f32 * sa
                                            + target.pixels[p_idx] as f32 * dst_w)
                                            / out_a)
                                            .clamp(0.0, 255.0)
                                            .round()
                                            as u8;
                                        target.pixels[p_idx + 1] = ((lit_g as f32 * sa
                                            + target.pixels[p_idx + 1] as f32 * dst_w)
                                            / out_a)
                                            .clamp(0.0, 255.0)
                                            .round()
                                            as u8;
                                        target.pixels[p_idx + 2] = ((lit_b as f32 * sa
                                            + target.pixels[p_idx + 2] as f32 * dst_w)
                                            / out_a)
                                            .clamp(0.0, 255.0)
                                            .round()
                                            as u8;
                                        target.pixels[p_idx + 3] = (out_a * 255.0).round() as u8;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            w0 += dw0_dx;
            w1 += dw1_dx;
        }
        row_w0 += dw0_dy;
        row_w1 += dw1_dy;
    }
}

#[inline]
fn edge_fn(ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32) -> f32 {
    (px - ax) * (by - ay) - (py - ay) * (bx - ax)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_png(img: &RgbaImage) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img.clone())
            .write_to(&mut buf, ImageFormat::Png)
            .unwrap();
        buf.into_inner()
    }

    #[test]
    fn validate_skin_png_accepts_64x64_and_64x32_and_rejects_invalid() {
        let valid_64 = make_png(&RgbaImage::new(64, 64));
        assert_eq!(
            validate_mojang_upload_skin_png(&valid_64).unwrap(),
            (64, 64)
        );

        let valid_32 = make_png(&RgbaImage::new(64, 32));
        assert_eq!(
            validate_mojang_upload_skin_png(&valid_32).unwrap(),
            (64, 32)
        );

        let invalid_dim = make_png(&RgbaImage::new(100, 100));
        assert!(validate_mojang_upload_skin_png(&invalid_dim).is_err());
        assert!(validate_mojang_upload_skin_png(b"not a png").is_err());
    }

    #[test]
    fn render_3d_skin_with_cape_produces_visible_front_and_back_pixels() {
        let skin = SkinTextureData::default_hatchy_skin();
        let mut cape_img = RgbaImage::from_pixel(64, 32, Rgba([0, 0, 0, 0]));
        for y in 1..17 {
            for x in 1..11 {
                cape_img.put_pixel(x, y, Rgba([220, 40, 40, 255]));
            }
        }
        let cape = CapeTextureData::from_png_bytes(&make_png(&cape_img)).unwrap();

        let front_cam = Skin3dCamera {
            yaw_rad: 0.0,
            pitch_rad: 0.0,
            ..Skin3dCamera::default()
        };
        let front = render_skin_3d_rgba(
            180,
            240,
            &skin,
            Some(&cape),
            SkinVariant3d::Classic,
            &front_cam,
        );
        // 画面中心（躯干区域）必须有不透明人物像素，而左上角保持透明背景
        assert_eq!(front.get_pixel(0, 0)[3], 0);
        assert_eq!(front.get_pixel(90, 120)[3], 255);

        // 旋转 180° 至背面，画布中央应渲染出红色披风像素（R 明显大于 B）
        let back_cam = Skin3dCamera {
            yaw_rad: std::f32::consts::PI,
            pitch_rad: 0.0,
            anim_mode: Skin3dAnimMode::Static,
            ..Skin3dCamera::default()
        };
        let back =
            render_skin_3d_rgba(180, 240, &skin, Some(&cape), SkinVariant3d::Slim, &back_cam);
        let center_px = *back.get_pixel(90, 125);
        assert_eq!(center_px[3], 255);
        assert!(
            center_px[0] > center_px[2] + 60,
            "背面中心应呈现红色披风，实际像素: {center_px:?}"
        );
    }

    #[test]
    fn ssaa_produces_smooth_edge_alpha_without_dark_halo() {
        let skin = SkinTextureData::default_hatchy_skin();
        let cam = Skin3dCamera {
            yaw_rad: -0.42,
            pitch_rad: 0.18,
            anim_mode: Skin3dAnimMode::Static,
            ..Skin3dCamera::default()
        };
        let img = render_skin_3d_rgba(200, 260, &skin, None, SkinVariant3d::Classic, &cam);
        // 斜角旋转下，2×2 SSAA 必须在人物轮廓边缘产生大量平滑过渡的半透明像素（不包括底部投影）
        let upper_partial_alpha = img
            .enumerate_pixels()
            .filter(|&(_, y, p)| y < 200 && p[3] > 0 && p[3] < 255)
            .count();
        assert!(
            upper_partial_alpha > 40,
            "期望 2×2 SSAA 在人物斜边缘产生平滑抗锯齿像素，实际仅 {upper_partial_alpha} 个"
        );
    }

    #[test]
    fn render_3d_back_equipment_modes_support_cape_elytra_and_none() {
        let skin = SkinTextureData::default_hatchy_skin();
        // 构造带红色披风区域 `(1..11, 1..17)` 与官方标准蓝色鞘翅区域 `(36..46, 2..22)` 的 64×32 贴图
        let mut tex_img = RgbaImage::from_pixel(64, 32, Rgba([0, 0, 0, 0]));
        for y in 1..17 {
            for x in 1..11 {
                tex_img.put_pixel(x, y, Rgba([220, 40, 40, 255]));
            }
        }
        for y in 2..22 {
            for x in 36..46 {
                tex_img.put_pixel(x, y, Rgba([40, 90, 230, 255]));
            }
        }
        let cape = CapeTextureData::from_png_bytes(&make_png(&tex_img)).unwrap();
        assert!(cape.has_elytra_pixels());

        let base_back = Skin3dCamera {
            yaw_rad: std::f32::consts::PI,
            pitch_rad: 0.0,
            anim_mode: Skin3dAnimMode::Static,
            ..Skin3dCamera::default()
        };

        let img_cape = render_skin_3d_rgba(
            180,
            240,
            &skin,
            Some(&cape),
            SkinVariant3d::Classic,
            &Skin3dCamera {
                back_mode: BackEquipmentMode::Cape,
                ..base_back
            },
        );
        let img_elytra = render_skin_3d_rgba(
            180,
            240,
            &skin,
            Some(&cape),
            SkinVariant3d::Classic,
            &Skin3dCamera {
                back_mode: BackEquipmentMode::Elytra,
                ..base_back
            },
        );
        let img_none = render_skin_3d_rgba(
            180,
            240,
            &skin,
            Some(&cape),
            SkinVariant3d::Classic,
            &Skin3dCamera {
                back_mode: BackEquipmentMode::None,
                ..base_back
            },
        );

        // 鞘翅模式下背面应出现大量蓝色鞘翅像素（B 明显大于 R），与披风/隐藏模式区分
        let blue_elytra_px = img_elytra
            .pixels()
            .filter(|p| p[3] == 255 && p[2] > p[0].saturating_add(50))
            .count();
        assert!(
            blue_elytra_px > 200,
            "鞘翅模式应渲染出明显的蓝色双翼像素，实际仅 {blue_elytra_px} 个"
        );
        assert_ne!(img_cape.as_raw(), img_elytra.as_raw());
        assert_ne!(img_elytra.as_raw(), img_none.as_raw());

        // 无披风贴图时切到鞘翅模式也应使用内置经典灰鞘翅渲染，和隐藏模式有明显差异
        let img_default_elytra = render_skin_3d_rgba(
            180,
            240,
            &skin,
            None,
            SkinVariant3d::Classic,
            &Skin3dCamera {
                back_mode: BackEquipmentMode::Elytra,
                ..base_back
            },
        );
        assert_ne!(img_default_elytra.as_raw(), img_none.as_raw());
    }
}
