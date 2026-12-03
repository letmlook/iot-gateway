//! 通过真实 CLI 验证报告输出契约，避免 --json 再次依赖 --out。
use std::path::PathBuf;
use std::process::{Command, Output};

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("bench-output-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_gateway-bench"))
            .current_dir(&self.0)
            .arg("--quick")
            .args(args)
            .output()
            .unwrap()
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn json_output_does_not_require_markdown_output() {
    let workspace = Workspace::new();
    let output = workspace.run(&["--json", "nested/run.json"]);
    assert!(output.status.success(), "{:?}", output);
    let path = workspace.0.join("nested/run.json");
    assert!(path.is_file(), "缺少 JSON 产物：{}", path.display());
    let report: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let metrics = report["metrics"].as_array().unwrap();
    assert!(!metrics.is_empty());
    assert!(metrics.iter().any(|m| m["value"].is_number()));
    assert!(metrics.iter().any(|m| m["value"].is_string()));
}

#[test]
fn markdown_and_json_can_be_written_together() {
    let workspace = Workspace::new();
    let output = workspace.run(&["--out", "report.md", "--json", "report.json"]);
    assert!(output.status.success(), "{:?}", output);
    assert!(std::fs::read_to_string(workspace.0.join("report.md"))
        .unwrap()
        .contains("| 指标 |"));
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(workspace.0.join("report.json")).unwrap()).unwrap();
    assert!(!report["metrics"].as_array().unwrap().is_empty());
}

#[test]
fn json_write_failure_reports_target_and_fails() {
    let workspace = Workspace::new();
    std::fs::write(workspace.0.join("blocked"), "不是目录").unwrap();
    let output = workspace.run(&["--json", "blocked/run.json"]);
    assert!(!output.status.success(), "不可写产物不应成功退出");
    assert!(String::from_utf8_lossy(&output.stderr).contains("blocked/run.json"));
}
