//! 工作日志开关配置（`config.toml` 的 `[worklog]` 段）。
//!
//! 只有一项 `enabled`：工作日志工具组（`worklog_search` 到 `worklog_delete`）整组进表或整组不进表。
//! 读走 `core::settings::load_feature_enabled`，写走 `save_feature_enabled`——与记忆、
//! 子代理等既有功能开关同一条链路，这里只补默认值与归一。
//!
//! 默认开启：工作日志是 Agent 的既有能力，升级后不该悄悄消失。

/// 缺省是否开启：`config.toml` 里没有 `[worklog]` 段时按开启处理。
pub const DEFAULT_WORKLOG_ENABLED: bool = true;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_enabled() {
        // 关掉工作日志是用户的显式选择，不是缺省行为。
        assert!(DEFAULT_WORKLOG_ENABLED);
    }
}
