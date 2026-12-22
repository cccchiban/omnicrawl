//! 后台任务工具的等待建议必须让模型知道：
//! 普通任务建议等待 5 分钟，编译类任务建议等待 10 分钟。
//! 这里直接通过工具目录构建结果校验，避免只改说明数据却漏掉注册后的模型可见文案。

use omnicrawl_controllers::tool_catalog::{build_agent_tools, ToolCatalogOptions};
use serde_json::Value;

fn tool_description<'a>(
    tools: &'a [omnicrawl_controllers::tool_catalog::ToolSpec],
    name: &str,
) -> &'a str {
    tools
        .iter()
        .find(|tool| tool.name == name)
        .unwrap_or_else(|| panic!("工具表缺少 {name}"))
        .description
        .as_str()
}

#[test]
fn background_wait_tools_recommend_normal_and_compile_wait_times() {
    let subagent_types = ["general-purpose".to_string()];
    let available = ["monitor", "subagent", "forum"];
    let tools = build_agent_tools(&ToolCatalogOptions {
        available: &available,
        subagent_types: &subagent_types,
        ..ToolCatalogOptions::default()
    })
    .expect("工具表应当构建成功");

    let subagent = tools
        .iter()
        .find(|tool| tool.name == "subagent")
        .expect("缺少 subagent");
    for expected in [
        "普通任务建议等待 5 分钟",
        "编译类任务建议等待 10 分钟",
        "timeout_seconds 默认 300",
        "timeout_seconds=300",
        "timeout_seconds=600",
    ] {
        assert!(
            subagent.description.contains(expected),
            "subagent 描述缺少「{expected}」：{}",
            subagent.description
        );
    }

    let schema: Value = serde_json::from_str(&subagent.argument_schema).expect("subagent schema");
    assert_eq!(schema["properties"]["timeout_seconds"]["minimum"], 1);
    assert_eq!(schema["properties"]["timeout_seconds"]["maximum"], 1800);
    assert_eq!(schema["properties"]["action"]["enum"][1], "wait");

    for name in ["subagent", "monitor"] {
        let description = tool_description(&tools, name);
        for expected in ["普通任务建议等待 5 分钟", "编译类任务建议等待 10 分钟"]
        {
            assert!(
                description.contains(expected),
                "{name} 描述缺少「{expected}」：{description}"
            );
        }
    }

    let monitor = tool_description(&tools, "monitor");
    assert!(monitor.contains("wait_seconds=300"), "{monitor}");
    assert!(monitor.contains("wait_seconds=600"), "{monitor}");
    assert!(subagent.description.contains("wait"), "{}", subagent.description);
}
