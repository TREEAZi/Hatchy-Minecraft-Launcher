//! NeoForge / Forge 版本列表查询与 Installer JAR 解析 + Processors 执行器。
//!
//! 安装流程：
//! 1. 下载 `installer.jar`（优先镜像源，失败自动回退官方 Maven）
//! 2. 解析内部 `install_profile.json` 与 `version.json`，提取 `maven/` 内嵌库至 `<mc_dir>/libraries/`
//! 3. 将定制命名后的 `version.json` 落盘至 `<mc_dir>/versions/<instance_name>/<instance_name>.json`
//! 4. 补全原版 Client JAR 与 `install_profile.json` 中处理器所需的依赖库
//! 5. 按顺序调用本机 Java 执行所有 `client` 侧 Processors（自动替换 `{MINECRAFT_JAR}`、`{SIDE}`、`[group:artifact:...]` 占位符）

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;

use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::download::{
    BatchOptions, BytesDownloadRequest, Checksum, DownloadControl, DownloadEngine, DownloadEvent,
    DownloadSource, FileDownloadRequest, MirrorSource, SourceStrategy, write_file_atomic,
};
use crate::error::{CoreError, Result};
use crate::java::{discover_java_installations, required_java_major, select_best_java};
use crate::loader::{LoaderKind, LoaderVersionOption};
use crate::meta::{Library, maven_coordinate_to_path};

#[derive(Debug, Deserialize)]
struct BmclNeoForgeItem {
    version: String,
}

#[derive(Debug, Deserialize)]
struct BmclForgeItem {
    version: String,
}

#[derive(Debug, Deserialize)]
struct NeoForgeMavenVersions {
    #[serde(default)]
    versions: Vec<String>,
}

/// 查询指定 MC 版本可用的 NeoForge 版本列表（默认优先 BMCLAPI，失败回退官方 Maven API）。
pub async fn list_neoforge_versions(
    client: &reqwest::Client,
    mc_version: &str,
) -> Result<Vec<LoaderVersionOption>> {
    list_neoforge_versions_with_mirror(client, mc_version, MirrorSource::Bmclapi).await
}

/// 按指定 `MirrorSource` 查询 NeoForge 可用版本列表（`Official` 直连官方，不请求 BMCLAPI）。
pub async fn list_neoforge_versions_with_mirror(
    client: &reqwest::Client,
    mc_version: &str,
    mirror: MirrorSource,
) -> Result<Vec<LoaderVersionOption>> {
    let engine = DownloadEngine::with_client(client.clone());
    if mirror == MirrorSource::Bmclapi {
        let bmcl_url = format!("https://bmclapi2.bangbang93.com/neoforge/list/{mc_version}");
        let bmcl_req = BytesDownloadRequest::new(
            format!("neoforge/list/{mc_version}"),
            SourceStrategy::Direct {
                url: bmcl_url,
                max_retries: 0,
            },
            4 * 1024 * 1024,
        );
        if let Ok(bytes) = engine.download_bytes(&bmcl_req, None).await
            && let Ok(items) = serde_json::from_slice::<Vec<BmclNeoForgeItem>>(&bytes)
        {
            let mut versions: Vec<LoaderVersionOption> = items
                .into_iter()
                .map(|i| {
                    let stable = !i.version.contains("beta") && !i.version.contains("alpha");
                    LoaderVersionOption {
                        version: i.version,
                        stable,
                    }
                })
                .collect();
            versions.reverse();
            return Ok(versions);
        }
    }

    // 官方 NeoForged Maven API 按前缀筛选（如 `1.21.4` 对应 `21.4.`，`26.3` 对应 `26.3.`）
    let official_url =
        "https://maven.neoforged.net/api/maven/versions/releases/net/neoforged/neoforge";
    let req = BytesDownloadRequest::new(
        "neoforge/official-versions",
        SourceStrategy::direct(official_url),
        8 * 1024 * 1024,
    );
    let bytes = engine.download_bytes(&req, None).await?;
    let parsed: NeoForgeMavenVersions = serde_json::from_slice(&bytes)?;
    let prefix = neoforge_prefix_for_mc(mc_version);

    let mut matched: Vec<LoaderVersionOption> = parsed
        .versions
        .into_iter()
        .filter(|v| v.starts_with(&prefix))
        .map(|v| {
            let stable = !v.contains("beta") && !v.contains("alpha");
            LoaderVersionOption { version: v, stable }
        })
        .collect();
    matched.reverse();
    Ok(matched)
}

/// 查询指定 MC 版本可用的 Forge 版本列表（默认优先 BMCLAPI，失败回退官方 Forge Maven XML）。
pub async fn list_forge_versions(
    client: &reqwest::Client,
    mc_version: &str,
) -> Result<Vec<LoaderVersionOption>> {
    list_forge_versions_with_mirror(client, mc_version, MirrorSource::Bmclapi).await
}

/// 按指定 `MirrorSource` 查询 Forge 可用版本列表（`Official` 直连官方 Forge Maven XML）。
pub async fn list_forge_versions_with_mirror(
    client: &reqwest::Client,
    mc_version: &str,
    mirror: MirrorSource,
) -> Result<Vec<LoaderVersionOption>> {
    let engine = DownloadEngine::with_client(client.clone());
    if mirror == MirrorSource::Bmclapi {
        let url = format!("https://bmclapi2.bangbang93.com/forge/minecraft/{mc_version}");
        debug!(mc_version, url = %url, "正在查询 Forge 可用版本（BMCLAPI）");
        let bmcl_req = BytesDownloadRequest::new(
            format!("forge/list/{mc_version}"),
            SourceStrategy::Direct {
                url,
                max_retries: 0,
            },
            4 * 1024 * 1024,
        );
        if let Ok(bytes) = engine.download_bytes(&bmcl_req, None).await
            && let Ok(items) = serde_json::from_slice::<Vec<BmclForgeItem>>(&bytes)
        {
            let mut versions: Vec<LoaderVersionOption> = items
                .into_iter()
                .map(|i| LoaderVersionOption {
                    version: i.version,
                    stable: true,
                })
                .collect();
            versions.reverse();
            return Ok(versions);
        }
    }

    // 官方 Forge Maven 元数据 XML 兜底
    let xml_req = BytesDownloadRequest::new(
        "forge/maven-metadata.xml",
        SourceStrategy::direct(
            "https://maven.minecraftforge.net/net/minecraftforge/forge/maven-metadata.xml",
        ),
        16 * 1024 * 1024,
    );
    let xml_bytes = engine.download_bytes(&xml_req, None).await?;
    let xml = String::from_utf8_lossy(&xml_bytes);
    let prefix = format!("{mc_version}-");
    let mut list: Vec<LoaderVersionOption> = Vec::new();
    let mut rest = xml.as_ref();
    while let Some(start) = rest.find("<version>") {
        rest = &rest[start + "<version>".len()..];
        let Some(end) = rest.find("</version>") else {
            break;
        };
        let raw = rest[..end].trim();
        rest = &rest[end + "</version>".len()..];
        if let Some(forge_ver) = raw.strip_prefix(&prefix) {
            let clean = forge_ver
                .strip_suffix(&format!("-{mc_version}"))
                .unwrap_or(forge_ver)
                .trim();
            if !clean.is_empty() && !list.iter().any(|item| item.version == clean) {
                list.push(LoaderVersionOption {
                    version: clean.to_string(),
                    stable: true,
                });
            }
        }
    }
    list.reverse();
    Ok(list)
}

#[derive(Debug, Deserialize)]
struct InstallProfile {
    #[serde(default)]
    json: Option<String>,
    #[serde(default)]
    data: HashMap<String, ProfileDataEntry>,
    #[serde(default)]
    processors: Vec<ProfileProcessor>,
    #[serde(default)]
    libraries: Vec<Library>,
}

#[derive(Debug, Deserialize)]
struct ProfileDataEntry {
    #[serde(default)]
    client: String,
}

#[derive(Debug, Deserialize)]
struct ProfileProcessor {
    #[serde(default)]
    sides: Vec<String>,
    jar: String,
    #[serde(default)]
    classpath: Vec<String>,
    #[serde(default)]
    args: Vec<String>,
}

/// 下载并执行 NeoForge / Forge Installer，生成最终版本 JSON 并执行全部 Client Processors。
#[allow(clippy::too_many_arguments)]
pub async fn install_neoforge_or_forge(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
    mc_dir: &Path,
    mc_version: &str,
    loader_kind: LoaderKind,
    loader_version: &str,
    instance_name: &str,
    concurrency: usize,
    control: Option<DownloadControl>,
    event_tx: Option<mpsc::UnboundedSender<DownloadEvent>>,
) -> Result<()> {
    if let Some(ctrl) = &control {
        ctrl.checkpoint().await?;
    }

    let (official_url, installer_name) = match loader_kind {
        LoaderKind::NeoForge => (
            format!(
                "https://maven.neoforged.net/releases/net/neoforged/neoforge/{loader_version}/neoforge-{loader_version}-installer.jar"
            ),
            format!("neoforge-{loader_version}-installer.jar"),
        ),
        LoaderKind::Forge => (
            format!(
                "https://maven.minecraftforge.net/net/minecraftforge/forge/{mc_version}-{loader_version}/forge-{mc_version}-{loader_version}-installer.jar"
            ),
            format!("forge-{mc_version}-{loader_version}-installer.jar"),
        ),
        _ => {
            return Err(CoreError::Loader(format!(
                "不支持使用 Forge 安装器安装 {:?}",
                loader_kind
            )));
        }
    };

    // 1. 经统一引擎下载 Installer JAR 至临时目录
    let cache_dir = mc_dir.join(".hatchy-installer-cache");
    tokio::fs::create_dir_all(&cache_dir).await?;
    let installer_path = cache_dir.join(&installer_name);

    let engine = DownloadEngine::with_client(client.clone());
    let installer_req = FileDownloadRequest::new(
        installer_name.clone(),
        SourceStrategy::from_download_source(source, &official_url),
        installer_path.clone(),
    );
    engine
        .download_file(&installer_req, control.as_ref(), None)
        .await?;

    // 2. 解压 install_profile.json、version.json、内嵌 data 与 maven/ 目录
    let extracted_data_dir = cache_dir.join(format!("data-{loader_version}"));
    let installer_clone = installer_path.clone();
    let libraries_dir = mc_dir.join("libraries");
    let data_dir_clone = extracted_data_dir.clone();

    let (profile, mut version_json_val) =
        tokio::task::spawn_blocking(move || -> Result<(InstallProfile, serde_json::Value)> {
            let file = std::fs::File::open(&installer_clone)?;
            let mut archive = zip::ZipArchive::new(file)?;

            // 读取 install_profile.json
            let profile: InstallProfile = {
                let mut entry = archive.by_name("install_profile.json").map_err(|_| {
                    CoreError::Loader(
                        "安装器缺少 install_profile.json（暂不支持极旧版 Forge）".into(),
                    )
                })?;
                let mut buf = String::new();
                entry.read_to_string(&mut buf)?;
                serde_json::from_str(&buf)?
            };

            // 读取 version.json
            let json_entry_name = profile
                .json
                .as_deref()
                .unwrap_or("version.json")
                .trim_start_matches('/');
            let version_val: serde_json::Value = {
                let mut entry = archive
                    .by_name(json_entry_name)
                    .map_err(|_| CoreError::Loader(format!("安装器缺少 {json_entry_name}")))?;
                let mut buf = String::new();
                entry.read_to_string(&mut buf)?;
                serde_json::from_str(&buf)?
            };

            // 解压 maven/ 与 data/ 条目
            for i in 0..archive.len() {
                let mut entry = archive.by_index(i)?;
                if entry.is_dir() {
                    continue;
                }
                let name = entry.name().to_string();
                let Some(safe_rel) = entry.enclosed_name() else {
                    continue;
                };

                if let Some(maven_rel) = name.strip_prefix("maven/") {
                    let out = libraries_dir.join(maven_rel);
                    if let Some(p) = out.parent() {
                        std::fs::create_dir_all(p)?;
                    }
                    let mut f = std::fs::File::create(&out)?;
                    std::io::copy(&mut entry, &mut f)?;
                } else if name.starts_with("data/") {
                    let out = data_dir_clone.join(safe_rel);
                    if let Some(p) = out.parent() {
                        std::fs::create_dir_all(p)?;
                    }
                    let mut f = std::fs::File::create(&out)?;
                    std::io::copy(&mut entry, &mut f)?;
                }
            }

            Ok((profile, version_val))
        })
        .await
        .map_err(|e| CoreError::Loader(format!("解析安装器任务异常: {e}")))??;

    // 3. 写入自定义实例名的 version.json
    if let Some(obj) = version_json_val.as_object_mut() {
        obj.insert(
            "id".to_string(),
            serde_json::Value::String(instance_name.to_string()),
        );
        obj.insert(
            "hatchyBaseVersion".to_string(),
            serde_json::Value::String(mc_version.to_string()),
        );
        obj.insert(
            "hatchyLoaderKind".to_string(),
            serde_json::Value::String(loader_kind.slug().to_string()),
        );
        obj.insert(
            "hatchyLoaderVersion".to_string(),
            serde_json::Value::String(loader_version.to_string()),
        );
    }

    let version_dir = mc_dir.join("versions").join(instance_name);
    let pretty_json = serde_json::to_string_pretty(&version_json_val)?;
    write_file_atomic(
        &version_dir.join(format!("{instance_name}.json")),
        pretty_json.as_bytes(),
    )
    .await?;

    // 4. 经统一引擎并发下载 install_profile.json 中的处理器依赖库
    let mut proc_lib_reqs = Vec::new();
    let lib_root = mc_dir.join("libraries");
    for lib in &profile.libraries {
        if let Some((rel, Some(artifact))) = lib.resolve_main_artifact() {
            if artifact.url.trim().is_empty() {
                continue;
            }
            let mut req = FileDownloadRequest::new(
                format!("installer-lib/{}", lib.name),
                SourceStrategy::from_download_source(source, &artifact.url),
                lib_root.join(rel),
            )
            .with_size(artifact.size);
            if let Some(sha1) = artifact.sha1 {
                req = req.with_checksum(Checksum::Sha1(sha1));
            }
            proc_lib_reqs.push(req);
        }
    }
    if !proc_lib_reqs.is_empty() {
        engine
            .download_batch(
                proc_lib_reqs,
                BatchOptions::new(concurrency),
                control.clone(),
                event_tx.clone(),
            )
            .await?;
    }

    // 5. 确保原版基础 Client JAR 就绪后再执行 Client Processors
    let client_jar_path = mc_dir
        .join("versions")
        .join(mc_version)
        .join(format!("{mc_version}.jar"));
    if !client_jar_path.exists() {
        crate::download::install_version_controlled(
            client,
            source,
            mc_dir,
            mc_version,
            None,
            concurrency,
            control.clone(),
            None,
        )
        .await?;
    }

    if !profile.processors.is_empty() {
        run_client_processors(
            mc_dir,
            mc_version,
            loader_kind.display_name(),
            &installer_path,
            &extracted_data_dir,
            &client_jar_path,
            &profile,
            control.as_ref(),
            event_tx.as_ref(),
        )
        .await?;
    }

    info!(
        instance = instance_name,
        loader = loader_kind.display_name(),
        loader_version,
        "NeoForge/Forge 安装器与处理器执行完成"
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_client_processors(
    mc_dir: &Path,
    mc_version: &str,
    loader_name: &str,
    installer_path: &Path,
    extracted_data_dir: &Path,
    client_jar_path: &Path,
    profile: &InstallProfile,
    control: Option<&DownloadControl>,
    event_tx: Option<&mpsc::UnboundedSender<DownloadEvent>>,
) -> Result<()> {
    if let Some(tx) = event_tx {
        let _ = tx.send(DownloadEvent::StageChanged {
            stage: format!("正在准备执行 {loader_name} 安装器处理器..."),
            can_pause: false,
        });
    }

    let java_list = discover_java_installations(None).await;
    let req_major = required_java_major(mc_version, None);
    let java = select_best_java(&java_list, req_major)
        .or_else(|| java_list.first())
        .ok_or_else(|| {
            CoreError::Java(format!(
                "执行 NeoForge/Forge 处理器需要 Java {req_major}，但本机未探测到可用 Java"
            ))
        })?;

    let libraries_dir = mc_dir.join("libraries");

    // 构造 `{KEY}` 数据替换表
    let mut data_map: HashMap<String, String> = HashMap::new();
    data_map.insert("SIDE".into(), "client".into());
    data_map.insert(
        "MINECRAFT_JAR".into(),
        client_jar_path.to_string_lossy().into_owned(),
    );
    data_map.insert(
        "INSTALLER".into(),
        installer_path.to_string_lossy().into_owned(),
    );
    data_map.insert("ROOT".into(), mc_dir.to_string_lossy().into_owned());
    data_map.insert(
        "LIBRARY_DIR".into(),
        libraries_dir.to_string_lossy().into_owned(),
    );

    for (k, entry) in &profile.data {
        let resolved = resolve_profile_token(&entry.client, &libraries_dir, extracted_data_dir);
        data_map.insert(k.clone(), resolved);
    }

    let sep = if cfg!(windows) { ";" } else { ":" };
    let client_processors: Vec<&ProfileProcessor> = profile
        .processors
        .iter()
        .filter(|p| p.sides.is_empty() || p.sides.iter().any(|s| s == "client"))
        .collect();
    let total_procs = client_processors.len();

    for (idx, proc_item) in client_processors.into_iter().enumerate() {
        if let Some(ctrl) = control
            && ctrl.is_cancelled()
        {
            return Err(CoreError::Cancelled);
        }
        if let Some(tx) = event_tx {
            let _ = tx.send(DownloadEvent::StageChanged {
                stage: format!(
                    "正在运行 {loader_name} 安装器处理器 ({}/{})...",
                    idx + 1,
                    total_procs
                ),
                can_pause: false,
            });
        }

        let jar_rel = maven_coordinate_to_path(&proc_item.jar).ok_or_else(|| {
            CoreError::Loader(format!("无效的处理器 Maven 坐标: {}", proc_item.jar))
        })?;
        let jar_path = libraries_dir.join(jar_rel);
        let main_class = read_jar_main_class(&jar_path)?;

        let mut cp_entries = vec![jar_path.to_string_lossy().into_owned()];
        for dep in &proc_item.classpath {
            if let Some(rel) = maven_coordinate_to_path(dep) {
                cp_entries.push(libraries_dir.join(rel).to_string_lossy().into_owned());
            }
        }
        let cp = cp_entries.join(sep);

        let mut args = vec!["-cp".to_string(), cp, main_class];
        for raw_arg in &proc_item.args {
            args.push(resolve_processor_arg(
                raw_arg,
                &data_map,
                &libraries_dir,
                extracted_data_dir,
            ));
        }

        debug!(step = idx + 1, jar = %proc_item.jar, "正在执行 Forge/NeoForge Processor");
        let mut cmd = Command::new(&java.path);
        cmd.args(&args)
            .current_dir(mc_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| CoreError::Loader(format!("启动处理器 {} 失败: {e}", proc_item.jar)))?;

        // 异步排空 stdout/stderr 避免子进程管道满阻塞，同时保留 child 可变引用供取消分支立即 kill
        let stdout_task = child.stdout.take().map(|mut out| {
            tokio::spawn(async move {
                let mut sink = tokio::io::sink();
                let _ = tokio::io::copy(&mut out, &mut sink).await;
            })
        });
        let stderr_task = child.stderr.take().map(|mut err| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let _ = tokio::io::AsyncReadExt::read_to_end(&mut err, &mut buf).await;
                buf
            })
        });

        let status = if let Some(ctrl) = control {
            tokio::select! {
                biased;
                _ = ctrl.wait_cancelled() => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(CoreError::Cancelled);
                }
                res = child.wait() => {
                    res.map_err(|e| CoreError::Loader(format!("执行处理器 {} 失败: {e}", proc_item.jar)))?
                }
            }
        } else {
            child
                .wait()
                .await
                .map_err(|e| CoreError::Loader(format!("执行处理器 {} 失败: {e}", proc_item.jar)))?
        };

        if let Some(t) = stdout_task {
            let _ = t.await;
        }
        let stderr_bytes = match stderr_task {
            Some(t) => t.await.unwrap_or_default(),
            None => Vec::new(),
        };

        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr_bytes);
            warn!(jar = %proc_item.jar, stderr = %stderr, "Processor 返回非零状态");
            return Err(CoreError::Loader(format!(
                "处理器 {} 执行失败 (code {:?}): {}",
                proc_item.jar,
                status.code(),
                stderr.lines().take(6).collect::<Vec<_>>().join(" | ")
            )));
        }
    }

    Ok(())
}

fn read_jar_main_class(jar_path: &Path) -> Result<String> {
    let file = std::fs::File::open(jar_path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let mut manifest = archive.by_name("META-INF/MANIFEST.MF").map_err(|_| {
        CoreError::Loader(format!(
            "处理器 JAR 缺少 MANIFEST.MF: {}",
            jar_path.display()
        ))
    })?;
    let mut content = String::new();
    manifest.read_to_string(&mut content)?;

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("Main-Class:") {
            let cls = rest.trim();
            if !cls.is_empty() {
                return Ok(cls.to_string());
            }
        }
    }

    Err(CoreError::Loader(format!(
        "处理器 JAR 清单缺少 Main-Class: {}",
        jar_path.display()
    )))
}

fn resolve_profile_token(raw: &str, libraries_dir: &Path, extracted_data_dir: &Path) -> String {
    if raw.starts_with('[') && raw.ends_with(']') && raw.len() > 2 {
        let coord = &raw[1..raw.len() - 1];
        if let Some(rel) = maven_coordinate_to_path(coord) {
            return libraries_dir.join(rel).to_string_lossy().into_owned();
        }
    }
    if raw.starts_with('/') {
        let trimmed = raw.trim_start_matches('/');
        return extracted_data_dir
            .join(trimmed)
            .to_string_lossy()
            .into_owned();
    }
    if raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2 {
        return raw[1..raw.len() - 1].to_string();
    }
    raw.to_string()
}

fn resolve_processor_arg(
    raw: &str,
    data_map: &HashMap<String, String>,
    libraries_dir: &Path,
    extracted_data_dir: &Path,
) -> String {
    if raw.starts_with('{') && raw.ends_with('}') && raw.len() > 2 {
        let key = &raw[1..raw.len() - 1];
        if let Some(val) = data_map.get(key) {
            return val.clone();
        }
    }
    resolve_profile_token(raw, libraries_dir, extracted_data_dir)
}

fn neoforge_prefix_for_mc(mc_version: &str) -> String {
    if let Some(rest) = mc_version.strip_prefix("1.") {
        format!("{rest}.")
    } else {
        format!("{mc_version}.")
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn neoforge_prefix_mapping() {
        assert_eq!(neoforge_prefix_for_mc("1.21.4"), "21.4.");
        assert_eq!(neoforge_prefix_for_mc("26.3"), "26.3.");
    }

    #[test]
    fn profile_token_resolves_maven_and_quotes() {
        let libs = PathBuf::from(r"E:\mc\libraries");
        let data = PathBuf::from(r"E:\mc\data");
        assert_eq!(resolve_profile_token("'client'", &libs, &data), "client");
        assert!(
            resolve_profile_token("[net.neoforged:srgutils:1.0.9]", &libs, &data)
                .ends_with("srgutils-1.0.9.jar")
        );
    }
}
