use super::*;

fn fixture() -> Settings {
    Settings {
        core: Core::Vanilla,
        version: "1.21.4".into(),
        min_mb: 512,
        max_mb: 1024,
        java: None,
        jvm_args: vec!["-Dexample=中文 空格".into()],
        java_major: Some(21),
        loader: None,
        jar: None,
        easytier_password: None,
        easytier_extra_ports: Vec::new(),
    }
}

#[test]
fn rename_preserves_world_and_skips_broken_sibling() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("旧名称");
    fs::create_dir(&path).unwrap();
    fs::write(path.join("server.jar"), []).unwrap();
    fs::write(path.join("world.dat"), b"world").unwrap();
    let bad = tmp.path().join("broken");
    fs::create_dir(&bad).unwrap();
    fs::write(bad.join(METADATA), "[").unwrap();
    let (list, warnings) = scan(tmp.path()).unwrap();
    assert_eq!((list.len(), warnings.len()), (1, 1));
    let settings = fixture();
    assert!(save_settings(&list[0], "broken", &settings).is_err());
    let dest = save_settings(&list[0], "新的 服务器", &settings).unwrap();
    assert_eq!(fs::read(dest.join("world.dat")).unwrap(), b"world");
    let list = scan(tmp.path()).unwrap().0;
    assert_eq!(list[0].name, "新的 服务器");
    assert!(
        list[0]
            .settings
            .start_args(&dest)
            .unwrap()
            .contains(&"-Dexample=中文 空格".to_string())
    );
}

#[tokio::test]
async fn eula_and_names_checked_before_creating_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("servers");
    assert!(
        install(
            root.clone(),
            "测试".into(),
            fixture(),
            false,
            crate::download::MirrorSource::Official,
            None
        )
        .await
        .is_err()
    );
    assert!(!root.exists());
    for name in ["../x", "..", "CON.txt", "x:y", "LPT1", "bad.", "a\\b", ""] {
        assert!(validate_name(name).is_err(), "{name}");
    }
    assert!(validate_name("服主 的服务器").is_ok());
}
