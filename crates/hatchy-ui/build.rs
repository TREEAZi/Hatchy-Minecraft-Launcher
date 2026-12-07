//! Windows 应用图标与版本元数据资源嵌入脚本（零外部构建依赖）。

fn main() {
    println!("cargo:rerun-if-changed=../../assets/icons/hatchy.ico");

    // Windows 默认主线程栈仅 1 MB，GPUI 深层视图树在 Debug 下极易栈溢出；
    // 提升至 8 MB（与 macOS / Linux 主线程默认栈齐平，也是 GPUI/Zed 官方推荐配置）。
    #[cfg(target_os = "windows")]
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bin=hatchy-ui=/STACK:8388608");
    }

    #[cfg(target_os = "windows")]
    embed_windows_resources();
}

#[cfg(target_os = "windows")]
fn embed_windows_resources() {
    use std::path::PathBuf;
    use std::process::Command;

    let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") else {
        return;
    };
    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return;
    };

    let ico_path = PathBuf::from(&manifest_dir)
        .join("..")
        .join("..")
        .join("assets")
        .join("icons")
        .join("hatchy.ico");
    if !ico_path.is_file() {
        return;
    }

    let Some(rc_exe) = find_rc_exe() else {
        return;
    };

    let ico_escaped = ico_path.display().to_string().replace('\\', "\\\\");
    let rc_content = format!(
        r#"1 ICON "{ico_escaped}"
1 VERSIONINFO
FILEVERSION 0,1,0,0
PRODUCTVERSION 0,1,0,0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "CompanyName", "Hatchy Project"
            VALUE "FileDescription", "Hatchy Minecraft Launcher"
            VALUE "FileVersion", "0.1.0"
            VALUE "InternalName", "hatchy-ui"
            VALUE "OriginalFilename", "hatchy-ui.exe"
            VALUE "ProductName", "Hatchy"
            VALUE "ProductVersion", "0.1.0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );

    let out_path = PathBuf::from(out_dir);
    let rc_file = out_path.join("hatchy_app.rc");
    let res_file = out_path.join("hatchy_app.res");

    if std::fs::write(&rc_file, rc_content).is_err() {
        return;
    }

    let status = Command::new(rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_file)
        .status();

    if let Ok(st) = status
        && st.success()
        && res_file.is_file()
    {
        println!("cargo:rustc-link-arg-bin=hatchy-ui={}", res_file.display());
    }
}

#[cfg(target_os = "windows")]
fn find_rc_exe() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    use std::process::Command;

    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }

    let kit_roots = [
        PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin"),
        PathBuf::from(r"E:\Windows Kits\10\bin"),
        PathBuf::from(r"D:\Windows Kits\10\bin"),
    ];
    for root in kit_roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        versions.sort();
        versions.reverse();
        for ver_dir in versions {
            let candidate = ver_dir.join("x64").join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}
