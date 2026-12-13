use super::*;
use std::io::Read;

pub(super) fn existing(dir: &Path) -> Result<Option<Settings>> {
    let mut candidates = Vec::new();
    let mut other_jars = Vec::new();
    for file in fs::read_dir(dir)? {
        let file = file?;
        if !file.file_type()?.is_file() {
            continue;
        }
        let name = file.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".jar") || name.contains("installer") {
            continue;
        }
        if name == "server.jar"
            || [
                "paper-",
                "purpur-",
                "folia-",
                "leaves-",
                "fabric-server",
                "quilt-server-launch",
                "forge-",
                "minecraft_server",
            ]
            .iter()
            .any(|p| name.starts_with(p))
        {
            candidates.push(name);
        } else {
            other_jars.push(name);
        }
    }
    let args_file = if cfg!(windows) {
        "win_args.txt"
    } else {
        "unix_args.txt"
    };
    let base = Settings {
        core: Core::Custom,
        version: "未知".into(),
        min_mb: 512,
        max_mb: 2048,
        java: None,
        loader: None,
        jar: None,
        java_major: None,
        jvm_args: Vec::new(),
        easytier_password: None,
        easytier_extra_ports: Vec::new(),
    };

    // 检测现代 NeoForge 服务端目录结构
    let neoforge_dir = dir.join("libraries/net/neoforged/neoforge");
    if neoforge_dir.is_dir() {
        for build in fs::read_dir(neoforge_dir)? {
            let build = build?;
            let loader = build.file_name().to_string_lossy().into_owned();
            if build.path().join(args_file).is_file() {
                let mut parts = loader.split('.');
                let mc_guess = match (parts.next(), parts.next()) {
                    (Some(a), Some(b)) if a.chars().all(|c| c.is_ascii_digit()) => {
                        if b == "0" {
                            format!("1.{a}")
                        } else {
                            format!("1.{a}.{b}")
                        }
                    }
                    _ => "未知".into(),
                };
                return Ok(Some(Settings {
                    core: Core::NeoForge,
                    version: mc_guess,
                    loader: Some(loader),
                    ..base
                }));
            }
        }
    }

    // 检测现代 Forge 服务端目录结构
    let forge_dir = dir.join("libraries/net/minecraftforge/forge");
    if forge_dir.is_dir() {
        for build in fs::read_dir(forge_dir)? {
            let build = build?;
            let name = build.file_name();
            if let Some((version, loader)) = name.to_str().and_then(|n| n.split_once('-'))
                && build.path().join(args_file).is_file()
            {
                return Ok(Some(Settings {
                    core: Core::Forge,
                    version: version.into(),
                    loader: Some(loader.into()),
                    ..base
                }));
            }
        }
    }

    if candidates.is_empty()
        && other_jars.len() == 1
        && (dir.join("eula.txt").is_file() || dir.join("server.properties").is_file())
    {
        candidates = other_jars;
    }
    // Fabric / Quilt / 旧版 Forge 常把原版 server.jar 放在启动 JAR 旁。
    candidates.sort_by_key(|name| {
        let priority = if name.starts_with("fabric-server")
            || name.starts_with("quilt-server-launch")
            || name.starts_with("forge-")
            || name.starts_with("paper-")
            || name.starts_with("purpur-")
            || name.starts_with("folia-")
            || name.starts_with("leaves-")
        {
            0
        } else if name == "server.jar" {
            1
        } else {
            2
        };
        (priority, name.clone())
    });
    let Some(jar) = candidates.into_iter().next() else {
        return Ok(None);
    };
    let mut settings = Settings {
        jar: Some(jar.clone()),
        ..base
    };
    let Ok(mut archive) = zip::ZipArchive::new(fs::File::open(dir.join(&jar))?) else {
        return Ok(Some(settings));
    };
    let read = |archive: &mut zip::ZipArchive<fs::File>, name: &str| -> Option<String> {
        let mut text = String::new();
        archive
            .by_name(name)
            .ok()?
            .take(128 * 1024)
            .read_to_string(&mut text)
            .ok()?;
        Some(text)
    };
    let manifest = read(&mut archive, "META-INF/MANIFEST.MF")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let hint = format!("{} {}", jar.to_ascii_lowercase(), manifest);
    settings.core = if hint.contains("purpur") {
        Core::Purpur
    } else if hint.contains("folia") {
        Core::Folia
    } else if hint.contains("leaves") {
        Core::Leaves
    } else if hint.contains("paper") {
        Core::Paper
    } else if hint.contains("quilt") {
        Core::Quilt
    } else if hint.contains("fabric") {
        Core::Fabric
    } else if hint.contains("neoforge") {
        Core::NeoForge
    } else if hint.contains("forge") {
        Core::Forge
    } else if hint.contains("net.minecraft.") || jar.starts_with("minecraft_server") {
        Core::Vanilla
    } else {
        Core::Custom
    };
    if let Some(version) = read(&mut archive, "version.json")
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v["id"].as_str().map(str::to_owned))
        .or_else(|| {
            read(&mut archive, "META-INF/versions.list")
                .and_then(|s| s.lines().next()?.split('\t').nth(1).map(str::to_owned))
        })
    {
        settings.version = version;
    }
    Ok(Some(settings))
}
