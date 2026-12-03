//! 网关服务入口：插件注册（.so 动态加载 + 可选内置）、REST API、前端静态资源、离线授权、用户管理。

mod alarms;
mod api;
mod backup;
mod config;
mod flow_runtime;
mod flows;
mod history;
mod license;
mod logging;
mod state;
mod users;
mod ws;

use axum::Router;
use gateway_core::proc_plugin::ProcessPluginLoader;
use gateway_core::{
    persist_load_json, persist_load_secret, persist_save_secret, Db, IntegrityMode, Manager,
    PersistError, PluginLoader,
};
use std::sync::Arc;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use config::Config;
use state::AppState;
use users::UserStore;

/// 把 spawn_blocking 的 JoinError 归一为 PersistError（与 persist 自由函数的包装一致）
fn join_err_to_persist(e: tokio::task::JoinError) -> PersistError {
    PersistError::Io(std::io::Error::other(e))
}

/// 定位进程隔离所需的 `gateway-plugin-host`：优先环境变量，其次与网关可执行文件同级目录。
fn plugin_host_bin(config: &crate::config::Config) -> std::path::PathBuf {
    if let Some(p) = &config.plugin_host_bin {
        return std::path::PathBuf::from(p);
    }
    let name = if cfg!(windows) {
        "gateway-plugin-host.exe"
    } else {
        "gateway-plugin-host"
    };
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(name)))
        .unwrap_or_else(|| std::path::PathBuf::from(name))
}

/// 注册内置静态插件：默认部署形态的插件来源，也是 .so 动态加载后的**逐插件**兜底。
///
/// 同名插件已注册（动态 .so 加载成功）时跳过——动态库优先，builtin 只补缺。
/// 返回实际注册的插件个数，供调用点决定是否打日志。
///
/// 缺陷修复（2026-11-23，rc.5 镜像验证发现）：此前兜底是「全或无」——只有动态加载
/// **一个插件都没有**时才整批注册 builtin。rc.5 镜像里 mqtt 等部分 .so 成功加载，
/// 而插件 ffi.rs 为占位符导致加载失败的北向（http/influxdb/tdengine）就永远拿不到
/// 实现；开发形态（无 plugins 目录）builtin 全量注册，该缺陷只在容器形态暴露。
fn register_builtin_plugins(mgr: &mut gateway_core::Manager) -> usize {
    // 缺哪个补哪个：同名已注册（.so 加载成功）时返回 0
    macro_rules! reg_south {
        ($name:literal, $ty:path) => {{
            if mgr.south_plugin($name).is_none() {
                mgr.register_south($name, Arc::new(<$ty>::new()));
                1
            } else {
                0
            }
        }};
    }
    macro_rules! reg_north {
        ($name:literal, $ty:path) => {{
            if mgr.north_plugin($name).is_none() {
                mgr.register_north($name, Arc::new(<$ty>::new()));
                1
            } else {
                0
            }
        }};
    }

    let mut n = 0;
    n += reg_south!("sim", plugin_sim::SimPlugin);
    n += reg_south!("s7", plugin_s7::S7Plugin);
    n += reg_south!("bacnet", plugin_bacnet::BacnetPlugin);
    n += reg_south!("ethernet-ip", plugin_ethernet_ip::EthernetIpPlugin);
    n += reg_south!("iec104", plugin_iec104::Iec104Plugin);
    n += reg_south!("modbus-tcp", plugin_modbus_tcp::ModbusTcpPlugin);
    n += reg_south!("modbus-rtu", plugin_modbus_rtu::ModbusRtuPlugin);
    // D 级审计（2026-11-22）：opcua 此前只能 .so 动态加载，默认部署形态下不可用。
    // 纳入 builtin（同 kafka 口径：默认构建为 stub——poll_group 恒为假零已由
    // config_schema 的 [STUB] 标注声明；`--features opcua-client` 时注册的就是
    // 完整客户端）。virb 保持 ffi-only（无 stub 形态，设计使然）。
    n += reg_south!("opcua", plugin_opcua::OpcuaPlugin);
    // 北向
    n += reg_north!("mqtt", plugin_mqtt::MqttPlugin);
    n += reg_north!("http", plugin_http::HttpPlugin);
    n += reg_north!("influxdb", plugin_influxdb::InfluxDbPlugin);
    n += reg_north!("tdengine", plugin_tdengine::TdEnginePlugin);
    // 缺陷④（docs/联调记录-2026-10-07.md §5.4）：kafka 纳入 builtin——默认构建
    // （无 kafka-client feature）注册的是 stub 模式：节点可创建、connection_status
    // 可观测（dropped_no_client 计数），config_schema 明确标注「当前构建为 stub，
    // 需 kafka-client feature 才真实发送」。kafka-client 不进默认 feature（rdkafka
    // 为重 C 库）；以 `--features kafka-client` 构建时这里注册的就是完整生产者客户端。
    n += reg_north!("kafka", plugin_kafka::KafkaPlugin);
    // 告警通知渠道（蓝图 §7 Q6，2026-11-21）：SMTP 北向。默认构建为 stub（同 kafka
    // 模式：schema 明确标注、connection_status 可观测）；`--features smtp-client`
    // 构建时注册的就是完整 lettre 发送客户端。与 flow 的 alarm_to_data 算子配合：
    // source → threshold_alarm → alarm_to_data → sink_north(smtp)。
    n += reg_north!("smtp", plugin_smtp::SmtpPlugin);
    n
}

#[tokio::main]

async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = Config::from_env();
    let node_log_names = config
        .log_dir_nodes
        .as_ref()
        .map(|_| std::sync::Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())));
    logging::init_logging(&config, node_log_names.clone());

    // 在创建数据库或加载插件之前初始化容器身份，避免产生半初始化的部署。
    license::initialize_identity(&config.data_dir).map_err(|message| {
        tracing::error!("machine_identity_unavailable: {}", message);
        std::io::Error::other(message)
    })?;

    let mut mgr = Manager::with_limits(config.bus_capacity, config.max_concurrent_polls);
    let mut loader_opt: Option<PluginLoader> = None;

    // 进程隔离模式下持有加载器：重启计数要从它这里读（见 /api/metrics）
    let mut isolated_loader: Option<Arc<ProcessPluginLoader>> = None;

    // 从 plugins_dir 加载动态库插件（Windows: .dll，Unix: .so）；若无目录或加载后无插件则使用内置
    if config.plugins_dir.exists() {
        if config.plugin_isolation.eq_ignore_ascii_case("process") {
            // 进程级隔离：每个插件一个子进程，插件 abort/段错误不会带走网关
            let bin = plugin_host_bin(&config);
            tracing::info!("plugin isolation: process (host={})", bin.display());
            let pl = Arc::new(ProcessPluginLoader::new(bin));
            match pl.load(&config.plugins_dir, &mut mgr).await {
                Ok(()) => {
                    tracing::info!("{} plugin process(es) started", pl.process_count().await);
                    isolated_loader = Some(pl.clone());
                }
                Err(e) => tracing::warn!("isolated plugin load failed: {}", e),
            }
            // 逐插件补齐 builtin（同名 .so 已加载的让位）——不再是「全或无」
            let added = register_builtin_plugins(&mut mgr);
            if added > 0 {
                tracing::info!(
                    "{} builtin plugin(s) registered as fallback for names missing from {}",
                    added,
                    config.plugins_dir.display()
                );
            }
        } else if let Ok(loader) = PluginLoader::load(&config.plugins_dir, &mut mgr) {
            loader_opt = Some(loader);
            // 逐插件补齐 builtin（同名 .so 已加载的让位）——不再是「全或无」
            let added = register_builtin_plugins(&mut mgr);
            if added > 0 {
                tracing::info!(
                    "{} builtin plugin(s) registered as fallback for names missing from {}",
                    added,
                    config.plugins_dir.display()
                );
            }
        } else {
            tracing::warn!(
                "load plugins from {} failed, using built-in",
                config.plugins_dir.display()
            );
            register_builtin_plugins(&mut mgr);
        }
    } else {
        // 无 plugins 目录时使用内置插件（开发/兼容）
        register_builtin_plugins(&mut mgr);
    }

    let mgr = Arc::new(mgr);

    // 历史存储（默认关闭）：通过总线旁路订阅落库，不依赖北向订阅关系
    let history_stats = std::sync::Arc::new(history::HistoryStats::default());
    let _history_recorder = if config.history_enabled {
        // 租户盖章：写入时按节点解析归属域（节点已删则丢弃样本并计写错误）
        let tenant_store = mgr.store.clone();
        let tenant_resolver: history::HistoryTenantResolver =
            std::sync::Arc::new(move |node_id: &str| {
                uuid::Uuid::parse_str(node_id)
                    .ok()
                    .map(gateway_sdk::NodeId)
                    .and_then(|id| tenant_store.node_get(id))
                    .map(|n| n.config.tenant_id)
            });
        match history::HistoryRecorder::start(
            config.history_cfg(),
            Some(mgr.bus()),
            mgr.data_flow_metrics.clone(),
            history_stats.clone(),
            Some(tenant_resolver),
        ) {
            Ok(r) => {
                tracing::info!("history storage enabled: {}", config.history_db().display());
                Some(r)
            }
            Err(e) => {
                tracing::warn!("history storage disabled (init failed): {}", e);
                None
            }
        }
    } else {
        None
    };

    if let Some(parent) = config.data_db().parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let db_path = config.data_db();
    let json_path = config.data_file();
    let secret = config.master_secret.as_deref();
    if secret.is_none() {
        tracing::warn!(
            "SECURITY: GATEWAY_SECRET_KEY (or a fixed GATEWAY_BACKUP_SECRET) is not set; \
node credentials such as MQTT passwords will be stored in PLAINTEXT in data.db. Set GATEWAY_SECRET_KEY to enable encryption at rest."
        );
    }
    if !db_path.exists() && json_path.exists() {
        if let Ok(Some(snap)) = persist_load_json(&json_path).await {
            if persist_save_secret(&db_path, &snap, secret).await.is_ok() {
                tracing::info!("migrated {} -> {}", json_path.display(), db_path.display());
            }
        }
    }

    // data.db 进程内共享长连接：integrity_check 门禁 → PRAGMA → ensure_schema 只在启动时做一次；
    // 快照与 users 表从此共用这一个连接。打开失败时降级为按次开连接的旧路径（自由函数），
    // 用户管理停用，不阻塞启动。
    let integrity = IntegrityMode::parse(&config.db_integrity);
    let db = match tokio::task::spawn_blocking({
        let db_path = db_path.clone();
        move || Db::open(&db_path, integrity)
    })
    .await
    {
        Ok(Ok(db)) => Some(db),
        Ok(Err(e)) => {
            tracing::error!(
                "data.db open failed: {}; falling back to per-operation connections",
                e
            );
            None
        }
        Err(e) => {
            tracing::error!(
                "data.db open task failed: {}; falling back to per-operation connections",
                e
            );
            None
        }
    };

    let loaded = match &db {
        Some(db) => {
            let db = Arc::clone(db);
            let secret_owned = secret.map(|s| s.to_string());
            tokio::task::spawn_blocking(move || db.load_snapshot(secret_owned.as_deref()))
                .await
                .unwrap_or_else(|e| Err(join_err_to_persist(e)))
        }
        None => persist_load_secret(&db_path, secret).await,
    };
    match loaded {
        Ok(Some(snap)) => {
            // 历史数据可能仍是明文口令：启用密钥后首次启动把它们加密回写
            if secret.is_some() && gateway_core::persist_has_plaintext_secrets(&snap) {
                let res = match &db {
                    Some(db) => {
                        let db = Arc::clone(db);
                        let snap = snap.clone();
                        let secret_owned = secret.map(|s| s.to_string());
                        tokio::task::spawn_blocking(move || {
                            db.save_snapshot(secret_owned.as_deref(), &snap)
                        })
                        .await
                        .unwrap_or_else(|e| Err(join_err_to_persist(e)))
                    }
                    None => persist_save_secret(&db_path, &snap, secret).await,
                };
                let _ = res;
                tracing::info!(
                    "encrypted existing plaintext credentials in {}",
                    db_path.display()
                );
            }
            // 在 apply_snapshot 前填充 node_log_names，确保节点启动后首次写日志即用节点名称
            if let Some(ref map) = node_log_names {
                if let Ok(mut m) = map.write() {
                    m.clear();
                    for n in &snap.nodes {
                        m.insert(n.id().0.to_string(), n.config.name.clone());
                    }
                }
            }
            mgr.apply_snapshot(&snap).await;
            tracing::info!("loaded snapshot from {}", db_path.display());
        }
        Ok(None) => {}
        Err(e) => {
            // 加载失败必须**拒绝启动**，不能「以空配置继续跑」：
            // 落盘是「UPSERT + 删除差集」的全量替换，空快照会把库里原有的
            // 节点/组/点位/订阅/规则全部 DELETE 掉 —— 一次启动就能把现场配置清空
            // （版本不匹配、库损坏、JSON 解析失败都会走到这里）。
            // 保留 data.db 不动，由运维修好库或换回匹配的版本再启动。
            tracing::error!(
                "persist load failed from {}: {} — refusing to start (an empty config would overwrite the existing database)",
                db_path.display(),
                e
            );
            return Err(format!("failed to load configuration from {}", db_path.display()).into());
        }
    }

    let _ = crate::config::STATIC_DIR.set(config.static_dir.clone());

    // 离线授权：启动时读取 license.dat，验签并校验机器码与到期时间
    let feature_manager = match license::load_and_verify_license(&config.license_path()) {
        Ok(payload) => {
            tracing::info!(
                expiry = %payload.expiry_date,
                features = ?payload.features,
                "license loaded and verified"
            );
            license::FeatureManager::with_license(payload)
        }
        Err(e) => {
            tracing::warn!("license not loaded (free mode): {}", e);
            license::FeatureManager::without_license()
        }
    };

    let user_store = match &db {
        Some(db) => match UserStore::open(Arc::clone(db), config.session_ttl_secs) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                tracing::warn!("user store open failed: {}, user management disabled", e);
                Arc::new(UserStore::empty())
            }
        },
        None => {
            tracing::warn!("data.db unavailable, user management disabled");
            Arc::new(UserStore::empty())
        }
    };

    // 首次初始化生成的随机管理员口令：只在本次生成时输出一次，登录后应删除 .admin_initial_password 并改密
    if let Some(pwd) = user_store.take_initial_password() {
        tracing::warn!(
            "SECURITY: 已为初始管理员 admin 生成随机口令（同时写入数据目录 .admin_initial_password，权限 0600）。请首次登录后立即修改口令并删除该文件。"
        );
        tracing::warn!("SECURITY: initial admin password = {}", pwd);
    }

    // 安全基线：生产环境不允许关闭认证；确需关闭时必须显式设置环境变量并接受告警
    if config.disable_auth {
        tracing::warn!(
            "SECURITY WARNING: API authentication is DISABLED (disable_auth=true). \
All /api endpoints are accessible without credentials, including write_tags (PLC write), restore and user management. \
Set disable_auth=false or unset GATEWAY_DISABLE_AUTH for any non-local deployment."
        );
    }
    if config.backup_secret_ephemeral {
        tracing::warn!(
            "SECURITY: GATEWAY_BACKUP_SECRET is not set; a random key was generated for this process. \
Backups created now can only be restored by this running instance. Set a fixed strong secret to restore elsewhere."
        );
    }

    let mut state = AppState::new(
        mgr,
        config.clone(),
        loader_opt,
        feature_manager,
        user_store,
        node_log_names,
        db,
    );
    state.plugin_processes = isolated_loader;
    state.sync_node_log_names();
    // 优雅退出时需要用到状态（state 随后会被 move 进 Router）
    let shutdown_state = state.clone();

    // 流程编排（v2.0 T1）：开机恢复全部 published 流程（设计 §3.2 重启恢复语义）
    state.flow_runtime.start_published(&state).await;

    // 后台合并落盘：把去抖窗口内的多次变更合并成一次 SQLite 事务，
    // 避免「改一个点位就全量重写一次配置库」的写放大。
    if config.persist_debounce_ms > 0 {
        let flusher = state.clone();
        let tick_ms = (config.persist_debounce_ms / 2).max(50);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_millis(tick_ms));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                if flusher.persist_pending() {
                    flusher.flush().await;
                }
            }
        });
    }

    // CORS：默认拒绝所有跨域来源（前端由本服务同源提供）；允许的来源需显式配置 GATEWAY_ALLOWED_ORIGINS
    let cors = if config.allowed_origins.is_empty() {
        CorsLayer::new()
    } else {
        let origins: Vec<axum::http::HeaderValue> = config
            .allowed_origins
            .iter()
            .filter_map(|o| o.parse().ok())
            .collect();
        if origins.is_empty() {
            tracing::warn!("GATEWAY_ALLOWED_ORIGINS contains no valid origin; cross-origin requests stay blocked");
            CorsLayer::new()
        } else {
            tracing::info!("CORS allowed origins: {:?}", config.allowed_origins);
            CorsLayer::new()
                .allow_origin(tower_http::cors::AllowOrigin::list(origins))
                .allow_methods([
                    axum::http::Method::GET,
                    axum::http::Method::POST,
                    axum::http::Method::PUT,
                    axum::http::Method::DELETE,
                    axum::http::Method::OPTIONS,
                ])
                .allow_headers([
                    axum::http::header::AUTHORIZATION,
                    axum::http::header::CONTENT_TYPE,
                ])
        }
    };

    let app = Router::new()
        .nest("/api", api::router(state.clone()))
        .layer(TraceLayer::new_for_http())
        .layer(cors)
        .with_state(state);

    let serve = Router::new()
        .merge(app)
        .fallback(api::serve_static_or_index);

    let addr: std::net::SocketAddr = match config.bind.parse::<std::net::IpAddr>() {
        Ok(ip) => std::net::SocketAddr::from((ip, config.port)),
        Err(_) => {
            tracing::warn!(
                "invalid bind address '{}', falling back to 0.0.0.0",
                config.bind
            );
            std::net::SocketAddr::from(([0, 0, 0, 0], config.port))
        }
    };
    tracing::info!("gateway listening on {}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    // ConnectInfo：限流中间件对白名单路径（auth/login）按客户端 IP 限流需要它
    axum::serve(
        listener,
        serve.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(shutdown_state.clone()))
    .await?;
    // 到这里说明：已停止接收新连接，且**在途请求都已结束**。
    // 此时停节点并强制落盘，最后一次配置变更才不会丢
    // （去抖窗口内只置脏标记，后台落盘任务又随进程一起退出）。
    // 流程任务先停（它们消费总线；节点停止前先撤消费者）
    shutdown_state.flow_runtime.stop_all().await;
    stop_running_nodes(&shutdown_state.manager).await;
    shutdown_state.flush().await;
    shutdown_state.optimize_db().await;
    Ok(())
}

/// 优雅退出：等待 SIGINT/SIGTERM，并通知所有 WS 客户端立即断开。
///
/// 返回后 axum 停止接收新连接并等待在途请求结束。
/// **停节点与落盘必须放在 `axum::serve(...).await` 返回之后**：否则 flush 会早于
/// 在途请求的 persist() —— 去抖窗口内只置了脏标记，后台落盘任务又随进程退出，
/// 最后一次配置变更就此丢失。
async fn shutdown_signal(state: AppState) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::warn!("install SIGTERM handler failed: {}", e);
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("SIGINT received, shutting down gracefully"),
        _ = terminate => tracing::info!("SIGTERM received, shutting down gracefully"),
    }

    // 第一步：向所有 WS 连接广播停机（Close 4002, "server shutting down"），
    // 让客户端立即感知并尽快断开/重连其他实例；随后在有界窗口内等待连接任务退出，
    // 保证关闭帧在停止节点（可能耗时较久）之前就已送达。
    let remaining = state
        .ws_shutdown
        .notify_and_drain(ws::WS_SHUTDOWN_DRAIN_TIMEOUT)
        .await;
    if remaining > 0 {
        tracing::warn!(
            "shutdown drain: {} ws connection(s) did not close within the drain window",
            remaining
        );
    }

    tracing::info!("gateway stopped");
}

/// 顺序停止运行中的节点，等待采集任务收敛，避免留下孤儿任务与半开的设备连接
async fn stop_running_nodes(manager: &std::sync::Arc<gateway_core::Manager>) {
    let running: Vec<_> = manager
        .nodes_list()
        .into_iter()
        .filter(|n| n.state == gateway_sdk::NodeState::Running)
        .map(|n| n.id())
        .collect();
    if !running.is_empty() {
        tracing::info!("stopping {} running node(s) before exit", running.len());
        for id in running {
            if let Err(e) = manager.node_stop(id).await {
                tracing::warn!(node = %id.0, "stop node during shutdown failed: {}", e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 缺陷④回归（docs/联调记录-2026-10-07.md §5.4）：
    /// builtin 必须注册 kafka 北向插件（默认构建为 stub 模式），且注册后即可建节点、
    /// connection_status 可查（dropped_no_client 可观测）、config_schema 标注构建形态。
    #[tokio::test]
    async fn builtin_kafka_registered_and_stub_node_status_observable() {
        let mut mgr = gateway_core::Manager::new();
        register_builtin_plugins(&mut mgr);

        let plugin = mgr
            .north_plugin("kafka")
            .expect("kafka must be registered as a builtin north plugin");
        assert_eq!(plugin.meta().name, "kafka");

        // config_schema 必须标注构建形态：stub 构建明确标 STUB，
        // kafka-client 构建则不得带 STUB（避免误导）
        let schema = plugin
            .config_schema()
            .expect("kafka must expose a config schema");
        let brokers = schema
            .params
            .iter()
            .find(|p| p.name == "brokers")
            .expect("brokers param must exist");
        let desc = [
            brokers.description.as_deref().unwrap_or_default(),
            brokers.description_zh.as_deref().unwrap_or_default(),
            brokers.description_en.as_deref().unwrap_or_default(),
        ]
        .join("|");
        if cfg!(feature = "kafka-client") {
            assert!(
                !desc.contains("STUB"),
                "full-client build schema must not claim STUB, got: {desc}"
            );
        } else {
            assert!(
                desc.contains("STUB") && desc.contains("kafka-client"),
                "stub build schema must state \"当前构建为 stub，需 kafka-client feature 才真实发送\", got: {desc}"
            );
        }

        // stub 模式：建节点 → connection_status 可查，dropped_no_client 键可观测
        let node_id = gateway_sdk::NodeId::new();
        let mut config = gateway_sdk::PluginConfig::new();
        config.insert("brokers".to_string(), serde_json::json!("localhost:9092"));
        plugin
            .open(node_id, config)
            .await
            .expect("creating a kafka node must succeed in the default (stub) build");
        let status = plugin
            .connection_status(node_id)
            .await
            .expect("connection_status must be available after open");
        assert_eq!(status["connected"], serde_json::json!(false));
        assert_eq!(status["dropped_no_client"], serde_json::json!(0));
        plugin.close(node_id).await.expect("close kafka node");
    }
}
