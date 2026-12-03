//! 离线机器码：原生部署保留硬件算法，容器显式绑定持久化部署身份。

use machineid_rs::{Encryption, HWIDComponent, IdBuilder};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const IDENTITY_ENV: &str = "GATEWAY_IDENTITY_FILE";
const IDENTITY_PREFIX: &str = "iot-gateway-container-v1:";

fn identity_path() -> Result<Option<PathBuf>, String> {
    match std::env::var_os(IDENTITY_ENV) {
        None => Ok(None),
        Some(path) if path.is_empty() => Err(format!(
            "{IDENTITY_ENV} 不能为空；请指定持久化身份文件，原生部署请取消此环境变量"
        )),
        Some(path) => Ok(Some(PathBuf::from(path))),
    }
}

/// 同一个入口用于启动验签、授权上传、API 和签发辅助程序。
/// 配置了身份文件时读取失败必须报错，不能回退到另一种机器码。
pub fn machine_id() -> Result<String, String> {
    match identity_path()? {
        Some(path) => machine_id_from_file(&path),
        None => hardware_machine_id(),
    }
}

fn identity_error(path: &Path, detail: impl std::fmt::Display) -> String {
    format!(
        "{IDENTITY_ENV}={}：{detail}；请检查持久化卷及文件权限，或从该部署备份恢复身份文件；不要删除身份后重新生成来修复授权",
        path.display()
    )
}

fn machine_id_from_file(path: &Path) -> Result<String, String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(256).read_to_string(&mut text))
        .map_err(|e| identity_error(path, e))?;
    if text.len() >= 256 {
        return Err(identity_error(path, "身份文件过长"));
    }
    let identity = text.trim();
    let uuid = identity
        .strip_prefix(IDENTITY_PREFIX)
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .filter(|id| id.get_version_num() == 4)
        .filter(|id| identity == format!("{IDENTITY_PREFIX}{id}"))
        .ok_or_else(|| {
            identity_error(
                path,
                "身份格式无效，期望 iot-gateway-container-v1:<小写 UUID v4>",
            )
        })?;
    // 固定版本与规范格式，机器码不随文件路径、容器 hostname、CPU、MAC 变化。
    Ok(hex::encode(Sha256::digest(
        format!("{IDENTITY_PREFIX}{uuid}").as_bytes(),
    )))
}

/// 仅在首次空数据卷启动时创建身份；已有身份永不覆盖。
/// 不使用进程缓存，文件损坏/丢失时后续查询与验签能够给出明确诊断。
pub fn initialize_identity(data_dir: &Path) -> Result<(), String> {
    if let Some(path) = identity_path()? {
        initialize_identity_file(&path, data_dir)?;
    }
    Ok(())
}

fn initialize_identity_file(path: &Path, data_dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => return machine_id_from_file(path).map(|_| ()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(identity_error(path, e)),
    }
    // 兼顾丢失身份和旧版容器升级：没有证据表明是全新部署时，不自动换身份。
    for name in ["license.dat", "data.db", "data.db.bak", "data.json"] {
        match std::fs::symlink_metadata(data_dir.join(name)) {
            Ok(_) => {
                return Err(identity_error(
                    path,
                    format!(
                        "身份文件缺失，但已有 {name}；旧容器迁移需显式创建身份并重新签发许可证"
                    ),
                ))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(identity_error(path, e)),
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| identity_error(path, e))?;
    let id = uuid::Uuid::new_v4();
    let temp = parent.join(format!(".container-identity-{id}.tmp"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| -> std::io::Result<()> {
        let mut file = options.open(&temp)?;
        writeln!(file, "{IDENTITY_PREFIX}{id}")?;
        file.sync_all()?;
        // 同目录硬链接以原子、不覆盖的方式发布完整文件；并发初始化者读取赢家。
        match std::fs::hard_link(&temp, path) {
            Ok(()) => {
                #[cfg(unix)]
                std::fs::File::open(parent)?.sync_all()?;
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
        }
    })();
    let _ = std::fs::remove_file(&temp);
    result.map_err(|e| identity_error(path, e))?;
    machine_id_from_file(path).map(|_| ())
}

/// 原生旧算法保持逐字节兼容，不改变组件、顺序、盐或 MAC 兜底。
fn hardware_machine_id() -> Result<String, String> {
    // 1) 系统/CPU 相关组件（跨平台，无需管理员权限）
    let mut builder = IdBuilder::new(Encryption::SHA256);
    builder
        .add_component(HWIDComponent::SystemID)
        .add_component(HWIDComponent::CPUCores)
        .add_component(HWIDComponent::MachineName);
    let system_part = builder.build("").map_err(|e| e.to_string())?;

    // 2) 首块非回环网卡的 MAC（无则用占位，保证同一策略）
    let mac_str = first_mac_string();

    // 3) 组合后再做一次 SHA-256，作为最终机器码
    let combined = format!("{}:{}", system_part, mac_str);
    let hash = Sha256::digest(combined.as_bytes());
    Ok(hex::encode(hash))
}

fn first_mac_string() -> String {
    match mac_address::get_mac_address() {
        Ok(Some(addr)) => addr.to_string(),
        Ok(None) | Err(_) => "no-mac".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_fingerprint_is_versioned_and_stable() {
        let dir = std::env::temp_dir().join(format!("identity-vector-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("identity");
        std::fs::write(
            &path,
            "iot-gateway-container-v1:6c76c3ef-b5e8-4e91-9105-83764149a9fb\n",
        )
        .unwrap();
        assert_eq!(
            machine_id_from_file(&path).unwrap(),
            "34c7588edd2b73f526f42bcb3e946bb58e84b75288d04cd5ebb13dadb842d25f"
        );
        std::fs::write(
            &path,
            format!("iot-gateway-container-v1:{}\n", uuid::Uuid::new_v4()),
        )
        .unwrap();
        assert_ne!(
            machine_id_from_file(&path).unwrap(),
            "34c7588edd2b73f526f42bcb3e946bb58e84b75288d04cd5ebb13dadb842d25f"
        );
        // 不能通过在有效前缀后填空格绕过有界读取校验。
        std::fs::write(
            &path,
            format!(
                "iot-gateway-container-v1:6c76c3ef-b5e8-4e91-9105-83764149a9fb{}garbage",
                " ".repeat(300)
            ),
        )
        .unwrap();
        assert!(machine_id_from_file(&path).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_initialization_publishes_one_complete_identity() {
        let dir = std::env::temp_dir().join(format!("identity-race-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("identity");
        let barrier = std::sync::Barrier::new(8);
        let ids = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        initialize_identity_file(&path, &dir).unwrap();
                        machine_id_from_file(&path).unwrap()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(ids.iter().all(|id| id == &ids[0]));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
