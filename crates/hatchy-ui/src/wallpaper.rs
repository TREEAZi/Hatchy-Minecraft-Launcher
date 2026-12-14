//! 自定义静态壁纸双图层预处理、缓存目录管理（`./hatchy`）与安全路径解析。
//!
//! 设计要点：
//! - 缓存目录固定位于可执行文件同级目录下的 `./hatchy` 文件夹（不存在时自动创建）；
//! - 后台线程一次性读取原图字节流并释放句柄，避免外部文件被锁或移动后失效；
//! - 生成两份 PNG：`wallpaper_raw_<ts>.png`（最大 `1920x1080` 等比高质量降采样）与
//!   `wallpaper_blur_<ts>.png`（基于降采样图执行半径 `12.0` 的离线高斯模糊）；
//! - 更换或清除壁纸时自动清理旧缓存文件，并用新时间戳文件名绕过 GPUI 纹理缓存。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use hatchy_storage::WallpaperConfig;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat};

/// 降采样清晰壁纸的最大宽度与最大高度（限制 4K/8K 原图显存占用）。
pub const WALLPAPER_MAX_WIDTH: u32 = 1920;
pub const WALLPAPER_MAX_HEIGHT: u32 = 1080;

/// 离线高斯模糊半径（sigma）。
pub const WALLPAPER_BLUR_SIGMA: f32 = 12.0;

/// 壁纸缓存文件夹名（位于可执行文件同级目录下）。
const WALLPAPER_CACHE_DIR_NAME: &str = ".hatchy/wallpaper";
const RAW_PREFIX: &str = "wallpaper_raw_";
const BLUR_PREFIX: &str = "wallpaper_blur_";

/// 已解析并确认磁盘存在的壁纸绝对路径（缓存于内存，避免渲染帧重复磁盘 I/O）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWallpaperPaths {
    pub raw_abs: PathBuf,
    pub blur_abs: Option<PathBuf>,
}

/// 后台预处理完成后返回的双图层相对路径与绝对路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedWallpaperResult {
    pub raw_rel: String,
    pub blur_rel: String,
    pub raw_abs: PathBuf,
    pub blur_abs: PathBuf,
}

/// 返回可执行文件同级基准目录（获取失败时安全回退到当前工作目录）。
pub fn executable_base_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// 返回指定基准目录下的 `./hatchy` 壁纸缓存目录。
pub fn wallpaper_cache_dir_in(base_dir: &Path) -> PathBuf {
    base_dir.join(WALLPAPER_CACHE_DIR_NAME)
}

/// 校验选中文件的扩展名是否为受支持的静态图片格式（PNG / JPG / JPEG / WebP）。
pub fn is_supported_wallpaper_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp"
            )
        })
}

/// 将配置中持久化的相对路径（如 `./hatchy/wallpaper_raw_123.png`）解析为绝对路径。
pub fn resolve_relative_wallpaper_path(base_dir: &Path, rel_path: &str) -> Option<PathBuf> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed
        .strip_prefix("./")
        .or_else(|| trimmed.strip_prefix(".\\"))
        .unwrap_or(trimmed);
    let candidate = Path::new(normalized);
    if candidate.is_absolute() {
        Some(candidate.to_path_buf())
    } else {
        Some(base_dir.join(candidate))
    }
}

/// 检查当前壁纸配置是否可用，并返回已验证存在的绝对文件路径。
pub fn resolve_active_wallpaper_in(
    base_dir: &Path,
    cfg: &WallpaperConfig,
) -> Option<ResolvedWallpaperPaths> {
    if !cfg.enabled {
        return None;
    }
    let raw_rel = cfg.raw_path.as_deref()?;
    let raw_abs = resolve_relative_wallpaper_path(base_dir, raw_rel)?;
    if !raw_abs.is_file() {
        return None;
    }
    let blur_abs = cfg
        .blur_path
        .as_deref()
        .and_then(|rel| resolve_relative_wallpaper_path(base_dir, rel))
        .filter(|path| path.is_file());

    Some(ResolvedWallpaperPaths { raw_abs, blur_abs })
}

/// 判断文件名是否属于 Hatchy 托管的壁纸缓存文件（`wallpaper_raw_*.png` 或 `wallpaper_blur_*.png`）。
fn is_managed_wallpaper_cache_file(file_name: &str) -> bool {
    file_name.ends_with(".png")
        && (file_name.starts_with(RAW_PREFIX) || file_name.starts_with(BLUR_PREFIX))
}

/// 删除 `./hatchy` 目录下除 `keep_files` 以外的全部旧壁纸缓存文件。
pub fn cleanup_old_wallpaper_files_in(base_dir: &Path, keep_files: &[&str]) -> usize {
    let cache_dir = wallpaper_cache_dir_in(base_dir);
    let Ok(entries) = std::fs::read_dir(&cache_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_managed_wallpaper_cache_file(name) || keep_files.contains(&name) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// 清除 `./hatchy` 目录下全部壁纸缓存文件。
pub fn clear_wallpaper_cache_in(base_dir: &Path) -> usize {
    cleanup_old_wallpaper_files_in(base_dir, &[])
}

/// 在后台线程池读取原图字节流、执行降采样与离线高斯模糊，并原子写入 `./hatchy` 目录。
pub fn process_and_cache_wallpaper_in(
    base_dir: &Path,
    source_path: &Path,
) -> Result<CachedWallpaperResult> {
    if !is_supported_wallpaper_extension(source_path) {
        bail!("仅支持 PNG、JPG、JPEG、WebP 格式的图片文件");
    }

    // 一次性读取原图字节流并立即关闭文件句柄，防止原图被锁或外部移动删除后失效
    let raw_bytes = std::fs::read(source_path)
        .with_context(|| format!("读取图片文件失败：{}", source_path.display()))?;
    if raw_bytes.is_empty() {
        bail!("所选图片文件内容为空");
    }

    let decoded = image::load_from_memory(&raw_bytes)
        .context("图片解码失败，请确认文件未损坏且为有效的 PNG/JPG/WebP 图像")?;
    let (src_w, src_h) = (decoded.width(), decoded.height());
    if src_w == 0 || src_h == 0 {
        bail!("图片尺寸无效");
    }

    // 1. 原画降采样图：仅当超出 1920x1080 时保持原始长宽比执行 Lanczos3 高质量缩放
    let resized: DynamicImage = if src_w > WALLPAPER_MAX_WIDTH || src_h > WALLPAPER_MAX_HEIGHT {
        decoded.resize(
            WALLPAPER_MAX_WIDTH,
            WALLPAPER_MAX_HEIGHT,
            FilterType::Lanczos3,
        )
    } else {
        decoded
    };
    let raw_rgba = DynamicImage::ImageRgba8(resized.to_rgba8());

    // 2. 离线模糊图：基于降采样图执行半径约 12.0 的离线高斯模糊
    let blur_rgba = raw_rgba.fast_blur(WALLPAPER_BLUR_SIGMA);

    // 3. 确保 `./hatchy` 目录存在并写入带毫秒时间戳的双 PNG 文件
    let cache_dir = wallpaper_cache_dir_in(base_dir);
    std::fs::create_dir_all(&cache_dir)
        .with_context(|| format!("创建壁纸缓存目录失败：{}", cache_dir.display()))?;

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let raw_file_name = format!("{RAW_PREFIX}{timestamp}.png");
    let blur_file_name = format!("{BLUR_PREFIX}{timestamp}.png");

    let raw_abs = cache_dir.join(&raw_file_name);
    let blur_abs = cache_dir.join(&blur_file_name);

    if let Err(err) = raw_rgba.save_with_format(&raw_abs, ImageFormat::Png) {
        let _ = std::fs::remove_file(&raw_abs);
        return Err(err).context("保存降采样壁纸 PNG 失败");
    }
    if let Err(err) = blur_rgba.save_with_format(&blur_abs, ImageFormat::Png) {
        let _ = std::fs::remove_file(&raw_abs);
        let _ = std::fs::remove_file(&blur_abs);
        return Err(err).context("保存离线模糊壁纸 PNG 失败");
    }

    // 4. 新双图层均落盘成功后再清理旧缓存文件，确保失败时不影响原有壁纸
    cleanup_old_wallpaper_files_in(base_dir, &[raw_file_name.as_str(), blur_file_name.as_str()]);

    Ok(CachedWallpaperResult {
        raw_rel: format!("./{WALLPAPER_CACHE_DIR_NAME}/{raw_file_name}"),
        blur_rel: format!("./{WALLPAPER_CACHE_DIR_NAME}/{blur_file_name}"),
        raw_abs,
        blur_abs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    #[test]
    fn process_downsamples_4k_blurs_and_cleans_old_cache() {
        let base_dir =
            std::env::temp_dir().join(format!("hatchy-wallpaper-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base_dir);
        std::fs::create_dir_all(&base_dir).unwrap();

        // 预先放入旧缓存文件与无关文件（无关文件不应被误删）
        let cache_dir = wallpaper_cache_dir_in(&base_dir);
        std::fs::create_dir_all(&cache_dir).unwrap();
        let old_raw = cache_dir.join("wallpaper_raw_1000.png");
        let old_blur = cache_dir.join("wallpaper_blur_1000.png");
        let unrelated = cache_dir.join("keep_me.txt");
        std::fs::write(&old_raw, b"old").unwrap();
        std::fs::write(&old_blur, b"old").unwrap();
        std::fs::write(&unrelated, b"keep").unwrap();

        // 生成一张 2560x1440 的测试 PNG（16:9 超出 1080p）
        let src_path = base_dir.join("source_4k.png");
        let img = RgbaImage::from_pixel(2560, 1440, Rgba([64, 140, 220, 255]));
        img.save(&src_path).unwrap();

        let res = process_and_cache_wallpaper_in(&base_dir, &src_path).expect("预处理应成功");
        assert!(res.raw_rel.starts_with("./hatchy/wallpaper_raw_"));
        assert!(res.blur_rel.starts_with("./hatchy/wallpaper_blur_"));
        assert!(res.raw_abs.is_file());
        assert!(res.blur_abs.is_file());

        // 校验降采样分辨率被限制在 1920x1080 且保持 16:9 比例
        let raw_loaded = image::open(&res.raw_abs).unwrap();
        assert_eq!((raw_loaded.width(), raw_loaded.height()), (1920, 1080));

        let blur_loaded = image::open(&res.blur_abs).unwrap();
        assert_eq!((blur_loaded.width(), blur_loaded.height()), (1920, 1080));

        // 旧缓存文件已删除，无关文件保留
        assert!(!old_raw.exists());
        assert!(!old_blur.exists());
        assert!(unrelated.exists());

        // 验证配置解析与清除缓存
        let cfg = WallpaperConfig {
            enabled: true,
            raw_path: Some(res.raw_rel.clone()),
            blur_path: Some(res.blur_rel.clone()),
            overlay_opacity: 0.45,
            blur_intensity: 0.5,
        };
        let resolved = resolve_active_wallpaper_in(&base_dir, &cfg).expect("应成功解析缓存路径");
        assert_eq!(resolved.raw_abs, res.raw_abs);
        assert_eq!(resolved.blur_abs.as_deref(), Some(res.blur_abs.as_path()));

        let removed = clear_wallpaper_cache_in(&base_dir);
        assert_eq!(removed, 2);
        assert!(!res.raw_abs.exists());
        assert!(!res.blur_abs.exists());
        assert!(unrelated.exists());

        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn process_rejects_invalid_extension_and_corrupted_bytes() {
        let base_dir =
            std::env::temp_dir().join(format!("hatchy-wallpaper-err-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base_dir);
        std::fs::create_dir_all(&base_dir).unwrap();

        let bad_ext = base_dir.join("not_image.txt");
        std::fs::write(&bad_ext, b"hello").unwrap();
        assert!(process_and_cache_wallpaper_in(&base_dir, &bad_ext).is_err());

        let broken_png = base_dir.join("broken.png");
        std::fs::write(&broken_png, b"not a valid png payload").unwrap();
        assert!(process_and_cache_wallpaper_in(&base_dir, &broken_png).is_err());

        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
