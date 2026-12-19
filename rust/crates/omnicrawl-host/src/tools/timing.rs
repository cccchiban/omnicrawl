//! 按调用计算 shell 超时与截止时间（TUI 与无头 TurnRunner 共用）。
//!
//! 计时只看墙钟，**不根据 stdout/stderr 是否有输出判断卡死**：长构建、编译等命令
//! 可能静默数分钟，按无输出误杀会破坏正常任务。

use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use omnicrawl_core::ToolResult;

/// 未显式指定 `timeout_seconds` 的 shell 内置默认超时（秒）。
pub const DEFAULT_SHELL_TIMEOUT_SECONDS: i64 = 120;

/// 可由取消令牌硬停（回收子进程树）的工具。
pub fn is_shell_tool(tool_name: &str) -> bool {
    matches!(tool_name, "bash" | "powershell")
}

/// 读取显式正整数 `timeout_seconds`；缺失、非正数、小数、超出 i64 正整数上限、
/// 布尔或非法值都视为未指定。
pub fn explicit_timeout_seconds(arguments: &Map<String, Value>) -> Option<i64> {
    let value = arguments.get("timeout_seconds")?;
    let parsed = match value {
        // `as_i64` 只接受能精确表示为 i64 的整数：小数与超出 i64 上限的值返回 None。
        Value::Number(number) => number.as_i64(),
        // `parse::<i64>` 同样拒绝小数与溢出。
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }?;
    (parsed > 0).then_some(parsed)
}

/// 单次调用的有效超时（秒），同批不同调用各自计时。
///
/// - shell 显式给了正整数 `timeout_seconds`：原样生效，**不受整批
///   `tool_timeout_seconds` 截断**（长时限能跑完，短时限也能立即生效）；
/// - shell 未显式给：使用用户配置的命令超时（内置默认 120 秒），并尊重更短的批次超时；
/// - 其它工具：仍使用整批 `tool_timeout_seconds`。
pub fn call_timeout_seconds(
    tool_name: &str,
    arguments: &Map<String, Value>,
    configured_command_timeout_seconds: i64,
    batch_tool_timeout_seconds: i64,
) -> i64 {
    let batch = batch_tool_timeout_seconds.max(1);
    if is_shell_tool(tool_name) {
        if let Some(explicit) = explicit_timeout_seconds(arguments) {
            return explicit;
        }
        let shell_default = if configured_command_timeout_seconds > 0 {
            configured_command_timeout_seconds
        } else {
            DEFAULT_SHELL_TIMEOUT_SECONDS
        };
        return shell_default.min(batch);
    }
    batch
}

/// 计算截止时刻；秒数大到 `Instant` 装不下时返回 `None`（不设超时，仍可取消）。
pub fn deadline_after_seconds(timeout_seconds: i64) -> Option<Instant> {
    let seconds = u64::try_from(timeout_seconds.max(1)).ok()?;
    Instant::now().checked_add(Duration::from_secs(seconds))
}

/// 用户手动中断单个工具调用后的回填结果：明确说明是否硬停，且禁止自动重试。
pub fn tool_interrupted_result(tool_name: &str) -> ToolResult {
    let output = if is_shell_tool(tool_name) {
        format!(
            "用户中断执行：{tool_name}。已请求终止进程树；请勿自动重试，继续前先核查是否已产生副作用。"
        )
    } else {
        format!(
            "用户中断等待：{tool_name}。该工具无法硬停止，仅停止等待，后台执行可能继续并产生副作用；请勿自动重试，先核查结果与副作用。"
        )
    };
    ToolResult {
        ok: false,
        full_output: output.clone(),
        output,
        error_code: None,
        retryable: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn shell_without_explicit_timeout_defaults_to_120_and_honors_shorter_batch() {
        let empty = args(json!({"command": "sleep 1"}));
        assert_eq!(
            call_timeout_seconds("bash", &empty, 120, 600),
            120,
            "未显式指定时 shell 默认 120 秒"
        );
        assert_eq!(call_timeout_seconds("powershell", &empty, 120, 600), 120);
        assert_eq!(
            call_timeout_seconds("bash", &empty, 300, 600),
            300,
            "保留用户配置的命令超时"
        );
        assert_eq!(
            call_timeout_seconds("bash", &empty, 120, 30),
            30,
            "更短的批次超时仍生效"
        );
        assert_eq!(
            call_timeout_seconds("read", &empty, 120, 600),
            600,
            "其他工具仍使用批次超时"
        );
    }

    #[test]
    fn explicit_positive_timeout_is_not_capped_by_batch_timeout() {
        let long = args(json!({"command": "sleep 1000", "timeout_seconds": 9999}));
        assert_eq!(call_timeout_seconds("bash", &long, 120, 600), 9999);
        assert_eq!(call_timeout_seconds("powershell", &long, 120, 600), 9999);

        let short = args(json!({"command": "sleep 1000", "timeout_seconds": 1}));
        assert_eq!(call_timeout_seconds("bash", &short, 120, 600), 1);

        let string_number = args(json!({"command": "x", "timeout_seconds": "42"}));
        assert_eq!(call_timeout_seconds("bash", &string_number, 120, 600), 42);
    }

    #[test]
    fn non_positive_or_invalid_timeout_is_treated_as_unspecified() {
        for value in [json!(0), json!(-5), json!(true), json!("abc"), json!(null)] {
            let arguments = args(json!({"command": "x", "timeout_seconds": value}));
            assert_eq!(explicit_timeout_seconds(&arguments), None);
            assert_eq!(call_timeout_seconds("bash", &arguments, 120, 600), 120);
        }
    }

    #[test]
    fn fractional_or_out_of_range_timeout_is_rejected() {
        let cases = [
            json!(1.5),
            json!(1.0),
            json!("1.5"),
            json!("1.0"),
            json!(9223372036854775808u64),
            json!("9223372036854775808"),
            json!(u64::MAX),
            json!(1e30),
        ];
        for value in cases {
            let arguments = args(json!({"command": "x", "timeout_seconds": value}));
            assert_eq!(
                explicit_timeout_seconds(&arguments),
                None,
                "应拒绝：{value}"
            );
            assert_eq!(
                call_timeout_seconds("bash", &arguments, 120, 600),
                120,
                "拒绝后回落默认命令超时：{value}"
            );
        }
    }

    #[test]
    fn huge_timeout_never_panics_on_instant_overflow() {
        // 平台时钟原点不同：只断言不 panic，且能表示时仍在未来。
        assert!(deadline_after_seconds(i64::MAX).is_none_or(|deadline| deadline > Instant::now()));
        assert!(deadline_after_seconds(1).is_some());
    }

    #[test]
    fn interrupted_results_distinguish_hard_stop_and_wait_only() {
        let shell = tool_interrupted_result("bash");
        assert!(!shell.ok);
        assert!(!shell.retryable, "用户中断不得自动重试");
        assert!(shell.output.contains("用户中断执行"));
        assert!(shell.output.contains("已请求终止进程树"));
        assert!(shell.output.contains("副作用"));

        let other = tool_interrupted_result("read");
        assert!(!other.ok);
        assert!(!other.retryable);
        assert!(other.output.contains("用户中断等待"));
        assert!(other.output.contains("无法硬停止"));
        assert!(other.output.contains("仅停止等待"));
        assert!(other.output.contains("副作用"));
    }
}
