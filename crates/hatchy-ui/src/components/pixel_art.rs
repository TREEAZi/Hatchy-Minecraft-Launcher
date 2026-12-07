//! 纯 GPUI 像素艺术矢量绘制组件（100% 还原 `docs/hatchy_prototype.html` 中的像素小鸡与蛋壳图标）。
//!
//! 相比单色 SVG 遮罩，使用 GPUI 原生绝对定位像素块可在任意 DPI 下保持锐利边缘、
//! 完整保留多色暖萌配色，并与 `AnimationExt` 无缝配合实现 120Hz+ 顺滑破壳动效。

use std::sync::{Arc, OnceLock};

use gpui_kit::{
    Div, Hsla, Image, ImageFormat, IntoElement, ObjectFit, ParentElement, Styled, StyledImage as _,
    div, img, px,
};
use hatchy_core::loader::LoaderKind;

use crate::theme::hex;

/// 单颗像素矩形描述：`(x, y, w, h, color)`，基于逻辑网格坐标系。
struct PixelRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    color: Hsla,
}

fn render_pixel_grid(grid: f32, size_px: f32, rects: &[PixelRect]) -> Div {
    let unit = size_px / grid;
    let mut container = div()
        .relative()
        .w(px(size_px))
        .h(px(size_px))
        .flex_shrink_0();
    for r in rects {
        container = container.child(
            div()
                .absolute()
                .left(px(r.x * unit))
                .top(px(r.y * unit))
                .w(px(r.w * unit))
                .h(px(r.h * unit))
                .bg(r.color),
        );
    }
    container
}

/// Hatchy 像素小鸡 Logo（16x16 网格，用于标题栏与品牌标识）。
pub fn pixel_chick_logo(size_px: f32) -> impl IntoElement {
    let rects = [
        PixelRect {
            x: 4.,
            y: 3.,
            w: 8.,
            h: 9.,
            color: hex(0xFFFFFF),
        },
        PixelRect {
            x: 5.,
            y: 2.,
            w: 6.,
            h: 1.,
            color: hex(0xFEF08A),
        },
        PixelRect {
            x: 4.,
            y: 12.,
            w: 8.,
            h: 1.,
            color: hex(0xFDE047),
        },
        PixelRect {
            x: 5.,
            y: 5.,
            w: 2.,
            h: 2.,
            color: hex(0x292524),
        },
        PixelRect {
            x: 9.,
            y: 5.,
            w: 2.,
            h: 2.,
            color: hex(0x292524),
        },
        PixelRect {
            x: 6.,
            y: 7.,
            w: 4.,
            h: 2.,
            color: hex(0xFB923C),
        },
        PixelRect {
            x: 7.,
            y: 9.,
            w: 2.,
            h: 2.,
            color: hex(0xF43F5E),
        },
    ];
    render_pixel_grid(16.0, size_px, &rects)
}

/// 侧边栏账号入口像素玩家头像（8x8 网格）。
pub fn pixel_player_avatar(size_px: f32) -> impl IntoElement {
    let rects = [
        PixelRect {
            x: 0.,
            y: 0.,
            w: 8.,
            h: 8.,
            color: hex(0xFDE047),
        },
        PixelRect {
            x: 1.,
            y: 1.,
            w: 6.,
            h: 6.,
            color: hex(0xFFFFFF),
        },
        PixelRect {
            x: 2.,
            y: 3.,
            w: 1.,
            h: 1.,
            color: hex(0x292524),
        },
        PixelRect {
            x: 5.,
            y: 3.,
            w: 1.,
            h: 1.,
            color: hex(0x292524),
        },
        PixelRect {
            x: 3.,
            y: 4.,
            w: 2.,
            h: 1.,
            color: hex(0xFB923C),
        },
        PixelRect {
            x: 3.,
            y: 5.,
            w: 2.,
            h: 1.,
            color: hex(0xF43F5E),
        },
    ];
    render_pixel_grid(8.0, size_px, &rects)
}

/// 完整小鸡蛋（空闲待命态，16x16 网格）。
pub fn pixel_egg_idle(size_px: f32) -> Div {
    let rects = [
        PixelRect {
            x: 6.,
            y: 2.,
            w: 4.,
            h: 1.,
            color: hex(0xFFFBEB),
        },
        PixelRect {
            x: 4.,
            y: 3.,
            w: 8.,
            h: 2.,
            color: hex(0xFFFBEB),
        },
        PixelRect {
            x: 3.,
            y: 5.,
            w: 10.,
            h: 6.,
            color: hex(0xFEF3C7),
        },
        PixelRect {
            x: 4.,
            y: 11.,
            w: 8.,
            h: 2.,
            color: hex(0xFDE68A),
        },
        PixelRect {
            x: 6.,
            y: 13.,
            w: 4.,
            h: 1.,
            color: hex(0xFCD34D),
        },
        PixelRect {
            x: 5.,
            y: 5.,
            w: 2.,
            h: 2.,
            color: hex(0xFFFFFF),
        },
        PixelRect {
            x: 9.,
            y: 8.,
            w: 2.,
            h: 2.,
            color: hex(0xF59E0B).opacity(0.35),
        },
    ];
    render_pixel_grid(16.0, size_px, &rects)
}

/// 出现锯齿裂纹的鸡蛋（破壳校验/启动中，16x16 网格）。
pub fn pixel_egg_crack(size_px: f32) -> Div {
    let rects = [
        PixelRect {
            x: 6.,
            y: 2.,
            w: 4.,
            h: 1.,
            color: hex(0xFFFBEB),
        },
        PixelRect {
            x: 4.,
            y: 3.,
            w: 8.,
            h: 2.,
            color: hex(0xFFFBEB),
        },
        PixelRect {
            x: 3.,
            y: 5.,
            w: 10.,
            h: 6.,
            color: hex(0xFEF3C7),
        },
        PixelRect {
            x: 4.,
            y: 11.,
            w: 8.,
            h: 2.,
            color: hex(0xFDE68A),
        },
        PixelRect {
            x: 6.,
            y: 13.,
            w: 4.,
            h: 1.,
            color: hex(0xFCD34D),
        },
        // 破壳锯齿裂纹
        PixelRect {
            x: 4.,
            y: 7.,
            w: 2.,
            h: 1.,
            color: hex(0x78350F),
        },
        PixelRect {
            x: 6.,
            y: 8.,
            w: 2.,
            h: 1.,
            color: hex(0x78350F),
        },
        PixelRect {
            x: 8.,
            y: 7.,
            w: 2.,
            h: 1.,
            color: hex(0x78350F),
        },
        PixelRect {
            x: 10.,
            y: 8.,
            w: 2.,
            h: 1.,
            color: hex(0x78350F),
        },
    ];
    render_pixel_grid(16.0, size_px, &rects)
}

/// 破壳探头小鸡 + 下半截蛋壳（游戏运行中，16x16 网格）。
pub fn pixel_chick_hatched(size_px: f32) -> Div {
    let rects = [
        // 探头小鸡
        PixelRect {
            x: 4.,
            y: 2.,
            w: 8.,
            h: 7.,
            color: hex(0xFFFFFF),
        },
        PixelRect {
            x: 5.,
            y: 4.,
            w: 2.,
            h: 2.,
            color: hex(0x292524),
        },
        PixelRect {
            x: 9.,
            y: 4.,
            w: 2.,
            h: 2.,
            color: hex(0x292524),
        },
        PixelRect {
            x: 6.,
            y: 6.,
            w: 4.,
            h: 2.,
            color: hex(0xFB923C),
        },
        PixelRect {
            x: 7.,
            y: 8.,
            w: 2.,
            h: 1.,
            color: hex(0xF43F5E),
        },
        // 下半截蛋壳
        PixelRect {
            x: 3.,
            y: 9.,
            w: 10.,
            h: 3.,
            color: hex(0xFEF3C7),
        },
        PixelRect {
            x: 4.,
            y: 12.,
            w: 8.,
            h: 2.,
            color: hex(0xFDE68A),
        },
        PixelRect {
            x: 5.,
            y: 8.,
            w: 2.,
            h: 1.,
            color: hex(0xFEF3C7),
        },
        PixelRect {
            x: 9.,
            y: 8.,
            w: 2.,
            h: 1.,
            color: hex(0xFEF3C7),
        },
    ];
    render_pixel_grid(16.0, size_px, &rects)
}

/// Hero 横幅右上角的装饰像素云。
pub fn pixel_clouds(opacity: f32) -> Div {
    let white = hex(0xFFFFFF).opacity(opacity);
    let soft = hex(0xFFFFFF).opacity(opacity * 0.75);
    div()
        .relative()
        .w(px(120.))
        .h(px(44.))
        .child(
            div()
                .absolute()
                .left(px(20.))
                .top(px(14.))
                .w(px(64.))
                .h(px(16.))
                .rounded(px(4.))
                .bg(white),
        )
        .child(
            div()
                .absolute()
                .left(px(36.))
                .top(px(6.))
                .w(px(32.))
                .h(px(14.))
                .rounded(px(4.))
                .bg(white),
        )
        .child(
            div()
                .absolute()
                .left(px(78.))
                .top(px(24.))
                .w(px(32.))
                .h(px(12.))
                .rounded(px(4.))
                .bg(soft),
        )
}

/// 返回新版 16×16 像素艺术 SVG 加载器图像缓存（`shape-rendering="crispEdges"`，`OnceLock` 全局复用）。
/// 旧版 v1 像素图标已同步独立提取保存至 `assets/icons/loaders/v1/*.svg`。
fn loader_svg_image(kind: LoaderKind) -> Arc<Image> {
    static VANILLA: OnceLock<Arc<Image>> = OnceLock::new();
    static FABRIC: OnceLock<Arc<Image>> = OnceLock::new();
    static QUILT: OnceLock<Arc<Image>> = OnceLock::new();
    static NEOFORGE: OnceLock<Arc<Image>> = OnceLock::new();
    static FORGE: OnceLock<Arc<Image>> = OnceLock::new();

    let (slot, bytes): (&OnceLock<Arc<Image>>, &'static [u8]) = match kind {
        LoaderKind::Vanilla => (
            &VANILLA,
            include_bytes!("../../../../assets/icons/loaders/vanilla.svg"),
        ),
        LoaderKind::Fabric => (
            &FABRIC,
            include_bytes!("../../../../assets/icons/loaders/fabric.svg"),
        ),
        LoaderKind::Quilt => (
            &QUILT,
            include_bytes!("../../../../assets/icons/loaders/quilt.svg"),
        ),
        LoaderKind::NeoForge => (
            &NEOFORGE,
            include_bytes!("../../../../assets/icons/loaders/neoforge.svg"),
        ),
        LoaderKind::Forge => (
            &FORGE,
            include_bytes!("../../../../assets/icons/loaders/forge.svg"),
        ),
    };

    Arc::clone(slot.get_or_init(|| Arc::new(Image::from_bytes(ImageFormat::Svg, bytes.to_vec()))))
}

/// 加载器品牌柔和主题色（供旧版带框像素图标徽章使用）。
#[allow(dead_code)]
fn loader_brand_tint(kind: LoaderKind) -> Hsla {
    match kind {
        LoaderKind::Vanilla => hex(0x22C55E),
        LoaderKind::Fabric => hex(0xD97706),
        LoaderKind::Quilt => hex(0x9333EA),
        LoaderKind::NeoForge => hex(0xF97316),
        LoaderKind::Forge => hex(0x64748B),
    }
}

/// 新版像素风加载器图标展示组件（无外框裸展示，直接按指定尺寸锐利渲染）。
pub fn loader_icon_badge(kind: LoaderKind, size_px: f32, _radius_px: f32) -> Div {
    div()
        .w(px(size_px))
        .h(px(size_px))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .child(svg_loader_icon(kind, size_px))
}

/// 新版（v2）高精多色矢量 SVG 加载器图标（无外槽版本）。
pub fn svg_loader_icon(kind: LoaderKind, size_px: f32) -> impl IntoElement {
    img(loader_svg_image(kind))
        .w(px(size_px))
        .h(px(size_px))
        .object_fit(ObjectFit::Contain)
}

/// 旧版（v1）带柔和品牌底色圆角槽的 16×16 像素加载器图标徽章（按要求完整保留，随时可切回使用）。
#[allow(dead_code)]
pub fn loader_icon_badge_pixel(kind: LoaderKind, box_size_px: f32, radius_px: f32) -> Div {
    let tint = loader_brand_tint(kind);
    let icon_size = (box_size_px * 0.72).round().max(16.0);
    div()
        .w(px(box_size_px))
        .h(px(box_size_px))
        .rounded(px(radius_px))
        .flex_shrink_0()
        .bg(tint.opacity(0.14))
        .border_1()
        .border_color(tint.opacity(0.30))
        .flex()
        .items_center()
        .justify_center()
        .child(pixel_loader_icon(kind, icon_size))
}

/// 旧版（v1）5 款加载器专属 16×16 像素图标（原版草方块 / Fabric 羊皮纸卷轴 / Quilt 拼布被 / NeoForge 橙狐狸 / Forge 铁砧，按要求完整保留）。
#[allow(dead_code)]
pub fn pixel_loader_icon(kind: LoaderKind, size_px: f32) -> Div {
    match kind {
        LoaderKind::Vanilla => pixel_vanilla_grass_block(size_px),
        LoaderKind::Fabric => pixel_fabric_scroll(size_px),
        LoaderKind::Quilt => pixel_quilt_patchwork(size_px),
        LoaderKind::NeoForge => pixel_neoforge_fox(size_px),
        LoaderKind::Forge => pixel_forge_anvil(size_px),
    }
}

/// 原版（Vanilla）：经典 Minecraft 草方块（16×16 网格）。
fn pixel_vanilla_grass_block(size_px: f32) -> Div {
    let rects = [
        // 泥土主体
        PixelRect {
            x: 2.,
            y: 5.,
            w: 12.,
            h: 9.,
            color: hex(0x9C6644),
        },
        PixelRect {
            x: 2.,
            y: 13.,
            w: 12.,
            h: 1.,
            color: hex(0x7F4F24),
        },
        // 泥土像素斑点纹理
        PixelRect {
            x: 3.,
            y: 8.,
            w: 2.,
            h: 2.,
            color: hex(0x7F4F24),
        },
        PixelRect {
            x: 7.,
            y: 10.,
            w: 2.,
            h: 2.,
            color: hex(0x7F4F24),
        },
        PixelRect {
            x: 11.,
            y: 7.,
            w: 2.,
            h: 2.,
            color: hex(0x7F4F24),
        },
        PixelRect {
            x: 5.,
            y: 11.,
            w: 1.,
            h: 2.,
            color: hex(0xB08968),
        },
        PixelRect {
            x: 10.,
            y: 10.,
            w: 2.,
            h: 1.,
            color: hex(0xB08968),
        },
        PixelRect {
            x: 8.,
            y: 7.,
            w: 1.,
            h: 1.,
            color: hex(0x6F4518),
        },
        // 顶部青翠草皮
        PixelRect {
            x: 2.,
            y: 2.,
            w: 12.,
            h: 3.,
            color: hex(0x22C55E),
        },
        PixelRect {
            x: 2.,
            y: 2.,
            w: 12.,
            h: 1.,
            color: hex(0x4ADE80),
        },
        PixelRect {
            x: 3.,
            y: 2.,
            w: 4.,
            h: 1.,
            color: hex(0x86EFAC),
        },
        // 参差垂落的像素草皮边
        PixelRect {
            x: 2.,
            y: 5.,
            w: 2.,
            h: 2.,
            color: hex(0x16A34A),
        },
        PixelRect {
            x: 5.,
            y: 5.,
            w: 2.,
            h: 1.,
            color: hex(0x22C55E),
        },
        PixelRect {
            x: 6.,
            y: 6.,
            w: 1.,
            h: 1.,
            color: hex(0x16A34A),
        },
        PixelRect {
            x: 9.,
            y: 5.,
            w: 2.,
            h: 2.,
            color: hex(0x16A34A),
        },
        PixelRect {
            x: 12.,
            y: 5.,
            w: 2.,
            h: 1.,
            color: hex(0x22C55E),
        },
        PixelRect {
            x: 13.,
            y: 6.,
            w: 1.,
            h: 1.,
            color: hex(0x16A34A),
        },
    ];
    render_pixel_grid(16.0, size_px, &rects)
}

/// Fabric：标志性羊皮纸卷轴（16×16 网格）。
fn pixel_fabric_scroll(size_px: f32) -> Div {
    let rects = [
        // 顶部木卷轴棒与两端轴头
        PixelRect {
            x: 2.,
            y: 2.,
            w: 12.,
            h: 2.,
            color: hex(0x9C7A54),
        },
        PixelRect {
            x: 2.,
            y: 2.,
            w: 1.,
            h: 2.,
            color: hex(0x6E5132),
        },
        PixelRect {
            x: 13.,
            y: 2.,
            w: 1.,
            h: 2.,
            color: hex(0x6E5132),
        },
        PixelRect {
            x: 3.,
            y: 2.,
            w: 10.,
            h: 1.,
            color: hex(0xC8A982),
        },
        // 羊皮纸卷身
        PixelRect {
            x: 4.,
            y: 4.,
            w: 8.,
            h: 8.,
            color: hex(0xF5ECD7),
        },
        PixelRect {
            x: 4.,
            y: 4.,
            w: 1.,
            h: 8.,
            color: hex(0xDFCFAF),
        },
        PixelRect {
            x: 11.,
            y: 4.,
            w: 1.,
            h: 8.,
            color: hex(0xFFFDF5),
        },
        // 织布纹理横纹
        PixelRect {
            x: 6.,
            y: 6.,
            w: 4.,
            h: 1.,
            color: hex(0xC2A87E),
        },
        PixelRect {
            x: 6.,
            y: 8.,
            w: 5.,
            h: 1.,
            color: hex(0xC2A87E),
        },
        PixelRect {
            x: 6.,
            y: 10.,
            w: 3.,
            h: 1.,
            color: hex(0xC2A87E),
        },
        // 底部卷轴棒
        PixelRect {
            x: 2.,
            y: 12.,
            w: 12.,
            h: 2.,
            color: hex(0x9C7A54),
        },
        PixelRect {
            x: 2.,
            y: 12.,
            w: 1.,
            h: 2.,
            color: hex(0x6E5132),
        },
        PixelRect {
            x: 13.,
            y: 12.,
            w: 1.,
            h: 2.,
            color: hex(0x6E5132),
        },
        PixelRect {
            x: 3.,
            y: 12.,
            w: 10.,
            h: 1.,
            color: hex(0xC8A982),
        },
    ];
    render_pixel_grid(16.0, size_px, &rects)
}

/// Quilt：标志性四色拼接百纳被（16×16 网格）。
fn pixel_quilt_patchwork(size_px: f32) -> Div {
    let rects = [
        // 深紫圆角外框
        PixelRect {
            x: 3.,
            y: 2.,
            w: 10.,
            h: 12.,
            color: hex(0x4C1D95),
        },
        PixelRect {
            x: 2.,
            y: 3.,
            w: 12.,
            h: 10.,
            color: hex(0x4C1D95),
        },
        // 四格彩色拼布
        PixelRect {
            x: 3.,
            y: 3.,
            w: 5.,
            h: 5.,
            color: hex(0xA855F7),
        },
        PixelRect {
            x: 4.,
            y: 4.,
            w: 2.,
            h: 2.,
            color: hex(0xD8B4FE),
        },
        PixelRect {
            x: 8.,
            y: 3.,
            w: 5.,
            h: 5.,
            color: hex(0xEC4899),
        },
        PixelRect {
            x: 10.,
            y: 4.,
            w: 2.,
            h: 2.,
            color: hex(0xF9A8D4),
        },
        PixelRect {
            x: 3.,
            y: 8.,
            w: 5.,
            h: 5.,
            color: hex(0x38BDF8),
        },
        PixelRect {
            x: 4.,
            y: 10.,
            w: 2.,
            h: 2.,
            color: hex(0xBAE6FD),
        },
        PixelRect {
            x: 8.,
            y: 8.,
            w: 5.,
            h: 5.,
            color: hex(0xFACC15),
        },
        PixelRect {
            x: 10.,
            y: 10.,
            w: 2.,
            h: 2.,
            color: hex(0xFEF08A),
        },
        // 中心拼接十字缝线
        PixelRect {
            x: 7.,
            y: 7.,
            w: 2.,
            h: 2.,
            color: hex(0xFFFFFF),
        },
        PixelRect {
            x: 7.,
            y: 4.,
            w: 1.,
            h: 2.,
            color: hex(0xF5F3FF),
        },
        PixelRect {
            x: 8.,
            y: 10.,
            w: 1.,
            h: 2.,
            color: hex(0xF5F3FF),
        },
        PixelRect {
            x: 4.,
            y: 8.,
            w: 2.,
            h: 1.,
            color: hex(0xF5F3FF),
        },
        PixelRect {
            x: 10.,
            y: 7.,
            w: 2.,
            h: 1.,
            color: hex(0xF5F3FF),
        },
    ];
    render_pixel_grid(16.0, size_px, &rects)
}

/// NeoForge：标志性橙白小狐狸头像（16×16 网格）。
fn pixel_neoforge_fox(size_px: f32) -> Div {
    let rects = [
        // 尖耳外轮廓与耳尖深棕
        PixelRect {
            x: 2.,
            y: 2.,
            w: 3.,
            h: 4.,
            color: hex(0xEA580C),
        },
        PixelRect {
            x: 2.,
            y: 2.,
            w: 2.,
            h: 1.,
            color: hex(0x7C2D12),
        },
        PixelRect {
            x: 3.,
            y: 4.,
            w: 1.,
            h: 2.,
            color: hex(0xFED7AA),
        },
        PixelRect {
            x: 11.,
            y: 2.,
            w: 3.,
            h: 4.,
            color: hex(0xEA580C),
        },
        PixelRect {
            x: 12.,
            y: 2.,
            w: 2.,
            h: 1.,
            color: hex(0x7C2D12),
        },
        PixelRect {
            x: 12.,
            y: 4.,
            w: 1.,
            h: 2.,
            color: hex(0xFED7AA),
        },
        // 橙色脸颊主体
        PixelRect {
            x: 3.,
            y: 5.,
            w: 10.,
            h: 6.,
            color: hex(0xF97316),
        },
        PixelRect {
            x: 5.,
            y: 4.,
            w: 6.,
            h: 2.,
            color: hex(0xFB923C),
        },
        PixelRect {
            x: 6.,
            y: 5.,
            w: 4.,
            h: 1.,
            color: hex(0xFDBA74),
        },
        // 雪白脸颊绒毛与尖下巴
        PixelRect {
            x: 3.,
            y: 9.,
            w: 3.,
            h: 3.,
            color: hex(0xFFFFFF),
        },
        PixelRect {
            x: 10.,
            y: 9.,
            w: 3.,
            h: 3.,
            color: hex(0xFFFFFF),
        },
        PixelRect {
            x: 5.,
            y: 10.,
            w: 6.,
            h: 3.,
            color: hex(0xFFFFFF),
        },
        PixelRect {
            x: 6.,
            y: 13.,
            w: 4.,
            h: 1.,
            color: hex(0xF1F5F9),
        },
        // 双眼与小黑鼻尖
        PixelRect {
            x: 5.,
            y: 8.,
            w: 2.,
            h: 2.,
            color: hex(0x1C1917),
        },
        PixelRect {
            x: 9.,
            y: 8.,
            w: 2.,
            h: 2.,
            color: hex(0x1C1917),
        },
        PixelRect {
            x: 5.,
            y: 8.,
            w: 1.,
            h: 1.,
            color: hex(0xFFFFFF),
        },
        PixelRect {
            x: 9.,
            y: 8.,
            w: 1.,
            h: 1.,
            color: hex(0xFFFFFF),
        },
        PixelRect {
            x: 7.,
            y: 11.,
            w: 2.,
            h: 1.,
            color: hex(0x1C1917),
        },
    ];
    render_pixel_grid(16.0, size_px, &rects)
}

/// Forge：标志性经典铁砧（16×16 网格）。
fn pixel_forge_anvil(size_px: f32) -> Div {
    let rects = [
        // 铁砧宽大顶面与左尖角
        PixelRect {
            x: 1.,
            y: 5.,
            w: 2.,
            h: 2.,
            color: hex(0x475569),
        },
        PixelRect {
            x: 3.,
            y: 4.,
            w: 11.,
            h: 3.,
            color: hex(0x475569),
        },
        PixelRect {
            x: 3.,
            y: 4.,
            w: 11.,
            h: 1.,
            color: hex(0xCBD5E1),
        },
        PixelRect {
            x: 2.,
            y: 5.,
            w: 1.,
            h: 1.,
            color: hex(0x94A3B8),
        },
        PixelRect {
            x: 4.,
            y: 6.,
            w: 9.,
            h: 1.,
            color: hex(0x334155),
        },
        // 铁砧收窄腰身
        PixelRect {
            x: 6.,
            y: 7.,
            w: 5.,
            h: 3.,
            color: hex(0x334155),
        },
        PixelRect {
            x: 9.,
            y: 7.,
            w: 2.,
            h: 3.,
            color: hex(0x475569),
        },
        // 铁砧稳重底座
        PixelRect {
            x: 3.,
            y: 10.,
            w: 10.,
            h: 3.,
            color: hex(0x1E293B),
        },
        PixelRect {
            x: 4.,
            y: 10.,
            w: 8.,
            h: 1.,
            color: hex(0x64748B),
        },
        PixelRect {
            x: 2.,
            y: 12.,
            w: 12.,
            h: 1.,
            color: hex(0x0F172A),
        },
    ];
    render_pixel_grid(16.0, size_px, &rects)
}
