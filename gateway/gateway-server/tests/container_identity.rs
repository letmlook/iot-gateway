//! 每个子进程单独设置环境，避免机器码模式污染同进程的其他测试。
use std::path::Path;
use std::process::Command;

fn run_child(case: &str, identity: Option<&Path>, data_dir: &Path) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "identity_child", "--nocapture"])
        .env("GATEWAY_IDENTITY_TEST_CHILD", case)
        .env("GATEWAY_IDENTITY_TEST_DATA", data_dir)
        .env_remove("GATEWAY_IDENTITY_FILE");
    if let Some(path) = identity {
        command.env("GATEWAY_IDENTITY_FILE", path);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn test_dir() -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("gateway-identity-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&path).unwrap();
    path
}

#[test]
fn configured_identity_is_required_and_never_falls_back_to_hardware() {
    let dir = test_dir();
    let path = dir.join("identity");
    run_child("missing", Some(&path), &dir);
    assert!(!path.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn identity_survives_new_processes_and_file_relocation() {
    let dir = test_dir();
    let identity = dir.join("identity");
    run_child("initialize", Some(&identity), &dir);
    let bytes = std::fs::read(&identity).unwrap();
    let expected = std::fs::read(dir.join("expected-id")).unwrap();
    std::fs::write(dir.join("license.dat"), b"existing license marker").unwrap();
    run_child("existing", Some(&identity), &dir);
    assert_eq!(std::fs::read(&identity).unwrap(), bytes);
    let renamed = dir.join("moved-identity");
    std::fs::rename(&identity, &renamed).unwrap();
    run_child("existing", Some(&renamed), &dir);
    assert_eq!(std::fs::read(dir.join("expected-id")).unwrap(), expected);
    // 身份文件单独丢失，不应根据仍在的许可证重新生成。
    run_child("refuse-initialize", Some(&identity), &dir);
    assert!(!identity.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn existing_data_prevents_silent_identity_regeneration() {
    for name in ["license.dat", "data.db", "data.db.bak", "data.json"] {
        let dir = test_dir();
        std::fs::write(dir.join(name), b"existing deployment").unwrap();
        run_child("refuse-initialize", Some(&dir.join("identity")), &dir);
        assert!(!dir.join("identity").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn corrupt_and_unknown_identity_formats_are_not_overwritten() {
    let dir = test_dir();
    let path = dir.join("identity");
    for contents in [
        "",
        "random-machine-id",
        "iot-gateway-container-v2:6c76c3ef-b5e8-4e91-9105-83764149a9fb",
        "iot-gateway-container-v1:00000000-0000-0000-0000-000000000000",
    ] {
        std::fs::write(&path, contents).unwrap();
        run_child("refuse-initialize", Some(&path), &dir);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
    }
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    run_child("refuse-initialize", Some(&path), &dir);
    run_child("refuse-initialize", Some(Path::new("")), &dir);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn native_mode_preserves_legacy_fingerprint() {
    let dir = test_dir();
    run_child("native", None, &dir);
    assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

async fn assert_missing_identity_api(dir: &Path) {
    use std::sync::Arc;
    use tower::ServiceExt;
    let db = gateway_core::Db::open(&dir.join("api.db"), gateway_core::IntegrityMode::Off).unwrap();
    let users = Arc::new(gateway_server::users::UserStore::open(db.clone(), 0).unwrap());
    let state = gateway_server::state::AppState::new(
        Arc::new(gateway_core::Manager::new()),
        gateway_server::config::Config {
            data_dir: dir.to_path_buf(),
            ..Default::default()
        },
        None,
        gateway_server::license::FeatureManager::without_license(),
        users,
        None,
        Some(db),
    );
    let app = axum::Router::new()
        .nest("/api", gateway_server::api::router(state.clone()))
        .with_state(state)
        .into_service();
    // 与生产一致：免认证端点，无授权文件时也能诊断身份错误。
    let request = axum::http::Request::builder()
        .uri("/api/license/machine-id")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "machine_identity_unavailable");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("GATEWAY_IDENTITY_FILE"));
}

#[test]
fn identity_child() {
    let Ok(case) = std::env::var("GATEWAY_IDENTITY_TEST_CHILD") else {
        return;
    };
    let dir = std::path::PathBuf::from(std::env::var_os("GATEWAY_IDENTITY_TEST_DATA").unwrap());
    use gateway_server::license::{initialize_identity, machine_id};
    match case.as_str() {
        "missing" => {
            let error = machine_id().expect_err("缺少身份必须拒绝回退硬件机器码");
            assert!(error.contains("GATEWAY_IDENTITY_FILE"), "{error}");
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap()
                .block_on(assert_missing_identity_api(&dir));
        }
        "initialize" => {
            initialize_identity(&dir).unwrap();
            let id = machine_id().unwrap();
            assert_eq!(id.len(), 64);
            std::fs::write(dir.join("expected-id"), id).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let path = std::env::var_os("GATEWAY_IDENTITY_FILE").unwrap();
                assert_eq!(
                    std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
        "existing" => {
            initialize_identity(&dir).unwrap();
            assert_eq!(
                machine_id().unwrap(),
                std::fs::read_to_string(dir.join("expected-id")).unwrap()
            );
        }
        "refuse-initialize" => {
            let error = initialize_identity(&dir).unwrap_err();
            assert!(error.contains("GATEWAY_IDENTITY_FILE"), "{error}");
            assert!(machine_id().is_err());
        }
        "native" => {
            use machineid_rs::{Encryption, HWIDComponent, IdBuilder};
            use sha2::{Digest, Sha256};
            // 固定旧版算法作为兼容性基准，禁止新实现改变组件、顺序、盐或 MAC 兜底。
            let mut builder = IdBuilder::new(Encryption::SHA256);
            builder
                .add_component(HWIDComponent::SystemID)
                .add_component(HWIDComponent::CPUCores)
                .add_component(HWIDComponent::MachineName);
            let system = builder.build("").unwrap();
            let mac = mac_address::get_mac_address()
                .ok()
                .flatten()
                .map(|m| m.to_string())
                .unwrap_or_else(|| "no-mac".into());
            let legacy = hex::encode(Sha256::digest(format!("{system}:{mac}").as_bytes()));
            initialize_identity(&dir).unwrap();
            assert_eq!(machine_id().unwrap(), legacy);
        }
        _ => panic!("未知测试场景"),
    }
}
