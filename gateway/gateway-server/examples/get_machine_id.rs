//! 获取当前设备的机器码；与服务器 API 和验签使用同一入口。
//! 运行：cargo run --example get_machine_id -p gateway-server
//! 容器身份模式须先由网关初始化持久化身份文件，本工具只读，不创建身份。

fn main() {
    match gateway_server::license::machine_id() {
        Ok(id) => println!("{}", id),
        Err(e) => {
            eprintln!("获取机器码失败: {}", e);
            std::process::exit(1);
        }
    }
}
