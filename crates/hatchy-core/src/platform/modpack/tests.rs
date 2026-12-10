//! 整合包统一探测、多格式清单解析、GBK 中文文件名回退解码与 Zip Slip 防护单元测试。

use std::io::{Cursor, Write};
use std::path::Path;

use encoding_rs::GB18030;
use zip::write::SimpleFileOptions;

use crate::loader::LoaderKind;
use crate::platform::curseforge::{
    CurseForgeModDetail, curseforge_class_id_to_subdir, curseforge_file_web_url,
};
use crate::platform::modpack::{
    ModpackFormat, OverrideStrategy, ParsedModpack, RemoteModSpec, ZipLayout, decode_text_bytes,
    decode_zip_entry_name, parse_curseforge_loader_id, parse_modpack_from_reader, safe_join,
    sanitize_zip_rel_path,
};

/// 使用 `zip::ZipWriter` 在内存中快速构造测试用 ZIP 字节流（UTF-8 条目名）。
fn build_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, data) in entries {
            if name.ends_with('/') {
                writer.add_directory(*name, opts).unwrap();
            } else {
                writer.start_file(*name, opts).unwrap();
                writer.write_all(data).unwrap();
            }
        }
        writer.finish().unwrap();
    }
    buf.into_inner()
}

/// 构造包含任意原始字节文件名（例如 Windows GBK/GB18030，且未置位 UTF-8 标志位 bit 11）的合法 STORE ZIP 字节流。
fn build_raw_name_zip_bytes(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central_dir = Vec::new();

    for (raw_name, data) in entries {
        let local_offset = out.len() as u32;
        let crc = crc32_ieee(data);
        let size = data.len() as u32;
        let name_len = raw_name.len() as u16;

        // Local File Header (flags = 0x0000，不含 UTF-8 位 0x0800)
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(raw_name);
        out.extend_from_slice(data);

        // Central Directory Header
        central_dir.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&crc.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&name_len.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u32.to_le_bytes());
        central_dir.extend_from_slice(&local_offset.to_le_bytes());
        central_dir.extend_from_slice(raw_name);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central_dir.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central_dir);

    // End of Central Directory Record
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn parse_bytes(bytes: Vec<u8>, path: &str) -> crate::error::Result<ParsedModpack> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    parse_modpack_from_reader(&mut archive, Path::new(path))
}

#[test]
fn detect_modrinth_mrpack_with_overrides_and_client_overrides() {
    let index = r#"{
        "name": "Fabulously Optimized",
        "versionId": "6.2.0",
        "summary": "超流畅原版增强整合包",
        "dependencies": {
            "minecraft": "1.21.4",
            "fabric-loader": "0.16.10"
        },
        "files": [
            {
                "path": "mods/sodium.jar",
                "hashes": { "sha1": "0123456789abcdef0123456789abcdef01234567" },
                "env": { "client": "required", "server": "unsupported" },
                "downloads": ["https://cdn.modrinth.com/data/AANobbMI/versions/1/sodium.jar"],
                "fileSize": 1024
            },
            {
                "path": "mods/server-only.jar",
                "env": { "client": "unsupported", "server": "required" },
                "downloads": ["https://cdn.modrinth.com/data/srv/versions/1/server.jar"],
                "fileSize": 512
            }
        ]
    }"#;

    let bytes = build_zip_bytes(&[
        ("modrinth.index.json", index.as_bytes()),
        ("overrides/config/sodium.json", b"{}"),
        ("client-overrides/options.txt", b"lang:zh_cn"),
    ]);

    let parsed = parse_bytes(bytes, "fo.mrpack").unwrap();
    assert_eq!(parsed.preview.format, ModpackFormat::Modrinth);
    assert_eq!(parsed.preview.name, "Fabulously Optimized");
    assert_eq!(parsed.preview.version.as_deref(), Some("6.2.0"));
    assert_eq!(parsed.preview.mc_version.as_deref(), Some("1.21.4"));
    assert_eq!(parsed.preview.loader_kind, LoaderKind::Fabric);
    assert_eq!(parsed.preview.loader_version.as_deref(), Some("0.16.10"));
    assert!(parsed.preview.runtime_auto_detected);
    assert_eq!(parsed.preview.remote_files_count, 1);
    assert_eq!(parsed.preview.override_files_count, 2);
    assert!(matches!(
        parsed.remote_files.as_slice(),
        [RemoteModSpec::Direct { rel_path, .. }] if rel_path == "mods/sodium.jar"
    ));
}

#[test]
fn detect_mcbbs_priority_over_curseforge_when_mods_bundled_and_parse_metadata() {
    let packmeta = r#"{
        "manifestType": "minecraftModpack",
        "name": "星海物语整合包",
        "version": "2.1",
        "author": "HMCL玩家",
        "description": "国内 HMCL 导出双清单整合包",
        "addons": [
            { "id": "game", "version": "1.20.1" },
            { "id": "forge", "version": "1.20.1-47.3.0" },
            { "id": "optifine", "version": "HD_U_I6" }
        ],
        "files": [
            { "type": "addon", "path": "options.txt", "force": false },
            { "type": "addon", "path": "mods/create.jar", "force": true }
        ],
        "launchInfo": {
            "minMemory": 4096,
            "javaArgument": ["-XX:+UseG1GC", "-Dfile.encoding=UTF-8"],
            "launchArgument": ["--demo"]
        }
    }"#;
    let cf_manifest = r#"{
        "manifestType": "minecraftModpack",
        "name": "星海物语整合包",
        "version": "2.1",
        "minecraft": {
            "version": "1.20.1",
            "modLoaders": [{ "id": "forge-47.3.0", "primary": true }]
        },
        "files": [{ "projectID": 328085, "fileID": 4835191, "required": true }],
        "overrides": "overrides"
    }"#;

    let bytes = build_zip_bytes(&[
        ("mcbbs.packmeta", packmeta.as_bytes()),
        ("manifest.json", cf_manifest.as_bytes()),
        ("overrides/mods/create.jar", b"fake-jar"),
        ("overrides/options.txt", b"fov:0.0"),
    ]);

    let parsed = parse_bytes(bytes, "pack.zip").unwrap();
    // 虽同时存在 manifest.json，但 Mod 已在 overrides 中打包且 mcbbs 无远程 curse 项，必须优先按 MCBBS 解析
    assert_eq!(parsed.preview.format, ModpackFormat::Mcbbs);
    assert_eq!(parsed.preview.name, "星海物语整合包");
    assert_eq!(parsed.preview.author.as_deref(), Some("HMCL玩家"));
    assert_eq!(parsed.preview.mc_version.as_deref(), Some("1.20.1"));
    assert_eq!(parsed.preview.loader_kind, LoaderKind::Forge);
    assert_eq!(parsed.preview.loader_version.as_deref(), Some("47.3.0"));
    assert_eq!(parsed.preview.remote_files_count, 0);
    assert_eq!(parsed.preview.curseforge_files_count, 0);
    assert_eq!(parsed.preview.override_files_count, 2);
    assert_eq!(parsed.preview.launch_hints.min_memory_mb, Some(4096));
    assert_eq!(
        parsed.preview.launch_hints.jvm_args,
        vec![
            "-XX:+UseG1GC".to_string(),
            "-Dfile.encoding=UTF-8".to_string()
        ]
    );
    assert_eq!(
        parsed.preview.launch_hints.game_args,
        vec!["--demo".to_string()]
    );
    assert!(
        parsed
            .preview
            .extra_addons
            .iter()
            .any(|s| s.contains("OptiFine"))
    );

    match &parsed.override_strategy {
        OverrideStrategy::Prefixes {
            prefixes,
            no_overwrite_paths,
        } => {
            assert_eq!(prefixes, &vec!["overrides/".to_string()]);
            assert!(no_overwrite_paths.contains("options.txt"));
            assert!(!no_overwrite_paths.contains("mods/create.jar"));
        }
        other => panic!("期望 Prefixes 策略，实际得到: {other:?}"),
    }
}

#[test]
fn detect_curseforge_with_single_top_wrapper_and_custom_overrides() {
    let manifest = r#"{
        "manifestType": "minecraftModpack",
        "manifestVersion": 1,
        "name": "Better MC [NEOFORGE]",
        "version": "v32",
        "author": "LunaPixel",
        "minecraft": {
            "version": "1.21.1",
            "modLoaders": [
                { "id": "neoforge-21.1.72", "primary": true }
            ]
        },
        "files": [
            { "projectID": 238222, "fileID": 5555555, "required": true },
            { "projectID": 306612, "fileID": 6666666, "required": false }
        ],
        "overrides": "custom_overrides"
    }"#;

    let bytes = build_zip_bytes(&[
        ("BetterMC外框目录/manifest.json", manifest.as_bytes()),
        ("BetterMC外框目录/custom_overrides/config/jei.toml", b"a=1"),
        (
            "BetterMC外框目录/custom_overrides/shaderpacks/s.zip",
            b"zip",
        ),
    ]);

    let parsed = parse_bytes(bytes, "bmc.zip").unwrap();
    assert_eq!(parsed.preview.format, ModpackFormat::CurseForge);
    assert_eq!(
        parsed.preview.stripped_top_dir.as_deref(),
        Some("BetterMC外框目录")
    );
    assert_eq!(parsed.preview.name, "Better MC [NEOFORGE]");
    assert_eq!(parsed.preview.mc_version.as_deref(), Some("1.21.1"));
    assert_eq!(parsed.preview.loader_kind, LoaderKind::NeoForge);
    assert_eq!(parsed.preview.loader_version.as_deref(), Some("21.1.72"));
    assert_eq!(parsed.preview.remote_files_count, 2);
    assert_eq!(parsed.preview.curseforge_files_count, 2);
    assert_eq!(parsed.preview.override_files_count, 2);
    assert!(matches!(
        &parsed.override_strategy,
        OverrideStrategy::Prefixes { prefixes, .. } if prefixes == &vec!["custom_overrides/".to_string()]
    ));

    // 校验 CurseForge 加载器 ID 解析与 classId 目录映射
    assert_eq!(
        parse_curseforge_loader_id("forge-47.2.0"),
        (LoaderKind::Forge, Some("47.2.0".to_string()))
    );
    assert_eq!(
        parse_curseforge_loader_id("fabric-0.16.9"),
        (LoaderKind::Fabric, Some("0.16.9".to_string()))
    );
    assert_eq!(
        parse_curseforge_loader_id("quilt-0.26.4"),
        (LoaderKind::Quilt, Some("0.26.4".to_string()))
    );
    assert_eq!(curseforge_class_id_to_subdir(Some(6), "jei.jar"), "mods");
    assert_eq!(
        curseforge_class_id_to_subdir(Some(12), "faithful.zip"),
        "resourcepacks"
    );
    assert_eq!(
        curseforge_class_id_to_subdir(Some(6552), "bsl.zip"),
        "shaderpacks"
    );

    let detail = CurseForgeModDetail {
        id: 238222,
        class_id: Some(6),
        slug: "jei".to_string(),
        name: "Just Enough Items (JEI)".to_string(),
        website_url: Some("https://www.curseforge.com/minecraft/mc-mods/jei".to_string()),
        icon_url: None,
    };
    assert_eq!(
        curseforge_file_web_url(Some(&detail), 238222, 5555555),
        "https://www.curseforge.com/minecraft/mc-mods/jei/files/5555555"
    );
    assert_eq!(
        curseforge_file_web_url(None, 238222, 5555555),
        "https://www.curseforge.com/projects/238222/files/5555555"
    );
}

#[test]
fn detect_multimc_prism_pack_with_instance_cfg() {
    let mmc_pack = r#"{
        "formatVersion": 1,
        "components": [
            { "uid": "net.minecraft", "version": "1.20.4" },
            { "uid": "org.quiltmc.quilt-loader", "version": "0.25.0" }
        ]
    }"#;
    let instance_cfg = "\
InstanceType=OneSix\n\
name=Prism 科技包\n\
MaxMemAlloc=6144\n\
MinMemAlloc=2048\n\
JvmArgs=-XX:+UseZGC -XX:+ZGenerational\n\
";

    let bytes = build_zip_bytes(&[
        ("Prism导出包/mmc-pack.json", mmc_pack.as_bytes()),
        ("Prism导出包/instance.cfg", instance_cfg.as_bytes()),
        ("Prism导出包/.minecraft/mods/demo.jar", b"jar"),
        ("Prism导出包/.minecraft/config/demo.cfg", b"k=v"),
    ]);

    let parsed = parse_bytes(bytes, "prism.zip").unwrap();
    assert_eq!(parsed.preview.format, ModpackFormat::MultiMc);
    assert_eq!(
        parsed.preview.stripped_top_dir.as_deref(),
        Some("Prism导出包")
    );
    assert_eq!(parsed.preview.name, "Prism 科技包");
    assert_eq!(parsed.preview.mc_version.as_deref(), Some("1.20.4"));
    assert_eq!(parsed.preview.loader_kind, LoaderKind::Quilt);
    assert_eq!(parsed.preview.loader_version.as_deref(), Some("0.25.0"));
    assert_eq!(parsed.preview.launch_hints.max_memory_mb, Some(6144));
    assert_eq!(parsed.preview.launch_hints.min_memory_mb, Some(2048));
    assert_eq!(
        parsed.preview.launch_hints.jvm_args,
        vec!["-XX:+UseZGC".to_string(), "-XX:+ZGenerational".to_string()]
    );
    assert_eq!(parsed.preview.override_files_count, 2);
}

#[test]
fn detect_generic_zip_auto_version_and_bare_mods_and_invalid_zip() {
    // 1) 包含 .minecraft/versions/<ver>/<ver>.json，自动识别 MC 版本与 Fabric 加载器
    let ver_json = r#"{
        "id": "1.20.1-Fabric",
        "inheritsFrom": "1.20.1",
        "libraries": [
            { "name": "net.fabricmc:fabric-loader:0.15.11" }
        ]
    }"#;
    let auto_zip = build_zip_bytes(&[
        (
            "B站整合包/.minecraft/versions/1.20.1-Fabric/1.20.1-Fabric.json",
            ver_json.as_bytes(),
        ),
        (
            "B站整合包/.minecraft/versions/1.20.1-Fabric/mods/sodium.jar",
            b"jar",
        ),
        ("B站整合包/.minecraft/options.txt", b"lang:zh_cn"),
    ]);
    let parsed_auto = parse_bytes(auto_zip, "bili.zip").unwrap();
    assert_eq!(parsed_auto.preview.format, ModpackFormat::GenericZip);
    assert_eq!(
        parsed_auto.preview.stripped_top_dir.as_deref(),
        Some("B站整合包")
    );
    assert_eq!(parsed_auto.preview.mc_version.as_deref(), Some("1.20.1"));
    assert_eq!(parsed_auto.preview.loader_kind, LoaderKind::Fabric);
    assert_eq!(
        parsed_auto.preview.loader_version.as_deref(),
        Some("0.15.11")
    );
    assert!(parsed_auto.preview.runtime_auto_detected);
    assert_eq!(parsed_auto.preview.override_files_count, 2);

    // 2) 根目录直接为 mods/ 与 config/，不能误剥离 mods/，且标记为待用户手动选择版本
    let bare_zip = build_zip_bytes(&[
        ("mods/example.jar", b"jar"),
        ("config/example.toml", b"a = true"),
    ]);
    let parsed_bare = parse_bytes(bare_zip, "裸包整合.zip").unwrap();
    assert_eq!(parsed_bare.preview.format, ModpackFormat::GenericZip);
    assert_eq!(parsed_bare.preview.stripped_top_dir, None);
    assert!(!parsed_bare.preview.runtime_auto_detected);
    assert_eq!(parsed_bare.preview.mc_version, None);
    assert_eq!(parsed_bare.preview.override_files_count, 2);

    // 3) 完全不含 Minecraft 特征目录的普通压缩包，返回明确中文错误
    let unrelated = build_zip_bytes(&[("docs/readme.txt", b"hello"), ("images/a.png", b"png")]);
    let err = parse_bytes(unrelated, "notes.zip").unwrap_err().to_string();
    assert!(
        err.contains("未在压缩包中检测到有效的整合包结构"),
        "实际错误文案：{err}"
    );
}

#[test]
fn gbk_gb18030_chinese_filenames_and_text_fallback_decode() {
    // 1) 直接解码 GBK 字节串（含常见中文与碰巧符合 UTF-8 的“联通”）
    let (gbk_normal, _, _) = GB18030.encode("我的整合包/mods/机械动力_汉化.jar");
    assert_eq!(
        decode_zip_entry_name(&gbk_normal),
        "我的整合包/mods/机械动力_汉化.jar"
    );

    let (gbk_liantong, _, _) = GB18030.encode("联通");
    assert_eq!(decode_zip_entry_name(&gbk_liantong), "联通");

    // 2) 文本内容 GBK 回退解码
    let (gbk_cfg, _, _) = GB18030.encode("name=中文实例名\n");
    assert_eq!(decode_text_bytes(&gbk_cfg), "name=中文实例名\n");

    // 3) 端到端构造真实 GBK 原始字节条目名的 ZIP，验证外框目录剥离与中文路径不乱码
    let (n1, _, _) = GB18030.encode("测试整合包/mcbbs.packmeta");
    let (n2, _, _) = GB18030.encode("测试整合包/overrides/mods/机械动力.jar");
    let (packmeta_gbk, _, _) = GB18030.encode(
        r#"{"name":"机械纪元","version":"1.0","addons":[{"id":"game","version":"1.20.1"},{"id":"forge","version":"47.3.0"}]}"#,
    );
    let zip_bytes = build_raw_name_zip_bytes(&[
        (n1.as_ref(), packmeta_gbk.as_ref()),
        (n2.as_ref(), b"jar-bytes"),
    ]);

    let parsed = parse_bytes(zip_bytes, "gbk.zip").unwrap();
    assert_eq!(parsed.preview.format, ModpackFormat::Mcbbs);
    assert_eq!(
        parsed.preview.stripped_top_dir.as_deref(),
        Some("测试整合包")
    );
    assert_eq!(parsed.preview.name, "机械纪元");
    assert!(
        parsed
            .layout
            .entries
            .iter()
            .any(|e| e.logical_path == "overrides/mods/机械动力.jar")
    );
}

#[test]
fn zip_slip_path_traversal_is_strictly_rejected() {
    let malicious_paths = [
        "",
        "../evil.txt",
        "..\\evil.txt",
        "mods/../../evil.jar",
        "/etc/passwd",
        "\\Windows\\System32\\evil.dll",
        "C:\\evil.txt",
        "D:/evil.jar",
        "C:evil.txt",
        "mods/foo:bar.jar",
        "mods/null\0byte.jar",
    ];

    for bad in malicious_paths {
        assert!(
            sanitize_zip_rel_path(bad).is_none(),
            "应当拦截非法路径: {bad:?}"
        );
        assert!(
            safe_join(Path::new("/inst"), bad).is_none(),
            "safe_join 应当拦截非法路径: {bad:?}"
        );
    }

    assert_eq!(
        sanitize_zip_rel_path("overrides\\mods\\./sodium.jar").as_deref(),
        Some("overrides/mods/sodium.jar")
    );
    assert!(safe_join(Path::new("/inst"), "mods/sodium.jar").is_some());

    // 端到端扫描含 Zip Slip 条目的真实 ZIP，验证恶意条目被计数并彻底过滤
    let zip_bytes = build_raw_name_zip_bytes(&[
        (b"../escape.txt", b"bad"),
        (b"C:/Windows/evil.dll", b"bad"),
        (b"mods/safe.jar", b"ok"),
    ]);
    let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
    let layout = ZipLayout::scan(&mut archive).unwrap();
    assert_eq!(layout.rejected_unsafe_entries, 2);
    assert_eq!(layout.entries.len(), 1);
    assert_eq!(layout.entries[0].logical_path, "mods/safe.jar");
}
