## Olem 代码智能

本仓库已接入 Olem（本地代码智能与验证引擎，MCP Server `olem`，full 模式）。工具：`olem.olem_explore`、`olem.olem_apply`、`olem.olem_verify`、`olem.olem_impact`、`olem.olem_code_mode`。

- 定位/追踪/读代码：优先 `olem.olem_explore`（词法/正则/AST/文件/大纲/切片，可批量），少做重复全文件读取；返回带 `rev` 的切片可直接用于编辑。
- 编辑：优先 `olem.olem_apply`（行范围/符号/块 + `rev` 乐观锁 + AST 语法门禁 + 原子落盘，可带 `verify: "affected"`）。
- 验证：优先 `olem.olem_verify`（快照隔离跑受影响测试，写围栏默认禁网）；也可用 `olem exec` 包装构建/测试日志。
- 改签名/结构前可先 `olem.olem_impact` 查看调用方、受影响测试与共变文件。
- MCP 未连接时的 CLI 等价入口：`olem explore --root . ...`、`olem verify --root . --scope affected --changed <file>`、`olem exec --root . -- <command>`。
- Olem 索引/守护进程数据在 `.git/olem/`，验证快照在临时目录；遇到冲突或失败按工具返回信息处理，不绕过。
