# AI Skill 安装使用规范

本文档说明如何为本项目安装、编写和使用 AI Skill。目标是用渐进式披露控制上下文成本：启动时只索引 Skill 元数据，并把元数据中的 `name` 整理成列表注入上下文；默认只有任务命中或用户手动调用时才读取完整 `SKILL.md`；也可显式选择一个常驻 Skill。

## 1. 先知道怎么用

Skill 是一组面向特定任务的专用指令。它不会替代工具权限确认，也不会自动执行高风险操作；它只告诉 Agent 在某类任务里应该按什么流程思考和交付。

常用命令：

```text
/skills
/skill:<skill-name> 你的任务描述
```

- `/skills`：查看当前已加载的 Skill；发现阶段的问题（路径不存在、同名冲突、名称不合法）会附在列表后面。
- `/skill:<skill-name>`：手动指定本轮使用某个 Skill（命中后正文注入本轮，未命中会列出可用名称）。
- 普通输入：上下文中已注入可用 Skill 名称列表；需要介绍与位置时用 `skill_search` 按 BM25 检索（范围含名称、描述与正文），命中后读取对应正文。
- 设置 → skills管理 → 常驻 Skill：可以勾选**多个**已安装的 Skill（也可以只勾一个，或一个都不勾）。勾选后正文每轮按勾选顺序注入稳定上下文，手动 Skill 回合结束和会话压缩不会移除常驻正文。手动调用某个常驻 Skill 时它只注入一次，其余常驻仍随上下文带上；其他 Skill 仍按需读取。展开候选后用空格逐条勾选，`Enter`/`Esc` 收起浮层。
- 配置为 `[skills] resident_skills = ["skill-a", "skill-b"]`；清空该数组表示无常驻。旧版的单值键 `resident_skill = "skill-a"` 仍可读，下一次在界面里改动时会自动写成 `resident_skills`。常驻会增加每轮输入上下文，应选择与长期工作匹配的 Skill。安全、审批和用户最新指令仍优先。

## 2. 安装到哪里

按作用域选择安装目录：

| 作用域 | 目录 | 适用场景 |
|------|------|----------|
| 项目级 | `.omnicrawl/skills/<skill-name>/SKILL.md` | 只给当前项目使用，推荐优先使用 |
| 个人级 | `~/.omnicrawl/skills/<skill-name>/SKILL.md` | 当前用户多个项目复用 |
| 企业级 | `$OMNICRAWL_ENTERPRISE_DIR/<skill-name>/SKILL.md` | 管理员统一分发 |

同名 Skill 的取舍规则是「先扫描到的作用域胜出」，扫描顺序为：企业级 → 个人级 → 项目级 → 额外路径。因此**企业级优先于个人级，个人级优先于项目级**；每次覆盖都会在 `/skills` 的发现诊断里留一条冲突记录。额外路径由 `config.toml` 的 `[skills].extra_paths` 指定（目录或 `.md` 文件，相对路径按工作区解析），排在最后扫描。

个人级 `~/.omnicrawl/skills/` 与项目级 `.omnicrawl/skills/` 目录会在 OmniCrawl 启动（`discover`）时自动创建，无需手工 `mkdir`。企业级目录由环境变量 `OMNICRAWL_ENTERPRISE_DIR` 显式指定，不自动创建。

推荐目录结构：

```text
.omnicrawl/skills/
└── python-code-review/
    ├── SKILL.md
    ├── references/
    │   └── checklist.md
    └── scripts/
        └── verify.py
```

## 3. 最小可用 Skill

`SKILL.md` 必须包含 YAML frontmatter。名称使用小写字母、数字和连字符，描述要写清楚触发场景。

```markdown
---
name: python-code-review
description: 审查 Python 代码的正确性、边界处理、测试覆盖和可维护性；适用于用户要求 review 或检查改动时。
disable-model-invocation: false
---

# Python Code Review

## 何时使用

当用户要求代码审查、检查改动、找风险或评估测试覆盖时使用。

## 工作流程

1. 先读取相关代码和 diff。
2. 优先列出 bug、回归风险和缺失测试。
3. 用文件路径和行号定位问题。
4. 如果没有发现问题，明确说明剩余风险。

## 输出要求

先给发现项，再给测试缺口，最后给简短总结。
```

字段规范：

| 字段 | 必填 | 规则 |
|------|------|------|
| `name` | 是 | 1-64 字符；仅 `a-z`、`0-9`、`-`；不能首尾为 `-`；不能连续 `--` |
| `description` | 是 | 不为空，最长 1024 字符；用于 `skill_search` 的 BM25 检索与浏览 |
| `disable-model-invocation` | 否 | `true` 时不会被模型通过 shell 主动读取，只能 `/skill:name` 手动调用 |

`description` 支持 YAML 块标量：`>-`（折叠成一行）或 `|`（保留换行），长描述可跨多行书写。

## 4. 渐进式披露规则

Agent 对 Skill 的读取分三层：

| 层级 | 何时发生 | 读取内容 | 目的 |
|------|----------|----------|------|
| L1 索引 | 程序启动或重新发现时 | `name`、`description`、位置、开关 | 低成本知道有哪些 Skill |
| L2 匹配 | 用户输入一轮任务时 | 用 `skill_search` 按需检索的索引元数据 | 判断是否需要某个 Skill |
| L3 加载 | 自动命中或 `/skill:name` 时 | 完整 `SKILL.md` 正文 | 注入专用流程和约束 |

L1 只把 Skill 元数据中的 `name` 整理成列表注入上下文（`<available_skills>`），不再整份拼进
描述与正文：完整目录会随数量线性膨胀，长索引里靠后的条目也容易被模型忽略。描述、位置等细节由
L2 的 `skill_search` 工具按需检索：

```text
skill_search(query="提取 B 站视频笔记", scope="project")
```

- `query`：关键词，与索引的 `name`、`description` 与**正文**一起走 BM25（CJK 按二字片段切分、
  英文与数字按整词，小写归一）；省略时按作用域列出全部，用于先浏览再决定。
- `scope`：`all`（缺省）、`project`、`user`、`enterprise`、`path`（由
  `[skills].extra_paths` 引入），用于精确限定检索范围。
- 结果固定取十条：BM25 判定哪些 Skill 命中，命中的按相关度从高到低截断。名次即优先级，
  最该被使用的 Skill 排在最前面。

正文进索引是有意为之：只检索名称与描述会漏掉「描述写得泛、正文才写清楚」的 Skill，而模型
判断该读哪个 Skill 时，正文里的关键词恰恰是最直接的证据。

带关键词检索时可选交给结构化决策模型重排（`decision_models.toml` 的
`[features] skill_search_rerank`，默认关闭）：先取更宽的候选池（最多 20 条）送审，按决策模型
给出的置信度排序，条数仍是十条；决策服务不可用时回退 BM25 名次。按作用域列出全部时不送审——
那一次没有「相关度」可判。

返回项只有索引元数据（`name`、`description`、`scope`、`location`、`score`、`reason`），
不含正文。`score` 是 BM25 的值；走重排时顺序由决策模型给出，可能与 `score` 的高低不一致。
判断命中后用 `bash`（`cat`/`sed -n`）或 `powershell`（`Get-Content`）打开 `location` 指向的 `SKILL.md` 读正文——这就是 L3。
`location` 可能落在工作区之外（个人级、企业级目录），因此不要用 `find`/`grep` 去找 Skill，
它们只看工作区。

L3 的另一条入口仍是 `/skill:<name>`：命中后正文以活动 Skill 块注入**本轮**，回合结束即换回常规上下文。

编写 Skill 时也要遵循这个思想：

- `description` 写触发条件，不写长流程。
- `SKILL.md` 正文只写执行当前技能必须知道的流程。
- 大段参考资料放到 `references/`，在正文里说明“需要时再读取哪个文件”。
- 脚本放到 `scripts/`，不要把长脚本粘进正文。
- 模板、图片等资源放到 `assets/`，正文只说明用途和路径。

## 5. 安装流程

### 5.0 默认决策

当用户已经给出 GitHub URL、仓库地址或本地路径，并明确要求“安装 Skill”时，Agent 不再询问安装位置、安装方式或安装后动作，按以下默认值执行：

| 项目 | 默认值 |
|------|--------|
| 安装位置 | 项目级 `.omnicrawl/skills/` |
| 安装方式 | 先检查仓库结构和 `SKILL.md` 元数据，再复制必要的 Skill 目录 |
| 单 Skill 仓库 | 只有 Skill 名称、描述与用户目标一致时才直接安装 |
| 泛称仓库 | 仓库名为 `skills`、`claude-skills`、`agent-skills` 等泛称时，必须检查 README、分支和 tag |
| 多 Skill 仓库 | 如果用户未指定名称，只询问要安装哪一个 |
| 安装后动作 | 只做下载、复制、校验和 `/skills` 可见性验证，不自动执行 Skill 任务 |

仍会保留工具级安全确认：联网下载、写入文件、执行命令时，终端会展示具体工具和参数供用户确认。这是执行安全边界，不属于低价值方案确认。

### 5.0.1 目标核对规则

安装外部 Skill 时，目标核对优先于复制动作。即使仓库默认分支只有一个 `SKILL.md`，也不能把“发现一个 Skill”直接等同于“用户想安装这个 Skill”。

必须按以下顺序判断：

1. 读取用户输入中的显式目标，例如 Skill 名称、用途关键词、仓库分支、README 指向或用户补充说明。
2. 在临时目录拉取或展开来源仓库，读取默认分支的 `SKILL.md` frontmatter，至少核对 `name` 和 `description`。
3. 读取 README 摘要，判断仓库主描述与默认分支 Skill 是否一致。
4. 如果仓库名是 `skills`、`claude-skills`、`agent-skills` 等泛称，或用户只给了泛称仓库 URL，没有给明确 Skill 名称，必须继续检查远程分支、tag 和子目录。
5. 如果默认分支 Skill 与用户目标在名称或用途上不一致，必须用用户目标关键词搜索分支、tag、目录名、README 和 `SKILL.md` 元数据。
6. 只有找到唯一且语义匹配的候选时，才可以继续安装；如果存在多个候选、候选不唯一或无法判断，必须暂停并让用户选择。

典型误判场景：

- 用户给出 `https://github.com/xxx/skills`，默认分支中存在 `baoyu-design`，但用户实际目标是 `web-fetcher`。
- 默认分支 `SKILL.md` 可用，但 README 或分支名显示目标 Skill 在 `feat-web-fetcher` 等其他分支。
- 同一仓库多个分支分别维护不同 Skill，默认分支不能代表用户目标。

### 5.1 本地创建

1. 在 `.omnicrawl/skills/<skill-name>/` 下创建 `SKILL.md`。
2. 填写 `name`、`description` 和正文。
3. 重启程序，或在下一次精确调用 `/skill:<skill-name>` 时让系统重新发现。
4. 输入 `/skills` 确认已加载。
5. 用 `/skill:<skill-name> 测试任务` 做一次端到端验证。

### 5.2 从外部仓库安装

当前项目没有内置联网安装器。规范做法是先把外部 Skill 目录复制到目标作用域，再按本项目字段规范检查：

1. 确认来源可信，避免安装未知脚本。
2. 在临时目录检查默认分支的 `SKILL.md`、README、目录结构和可安装候选。
3. 对泛称仓库或语义不一致场景，继续检查远程分支、tag 和子目录，直到找到唯一目标或需要用户确认。
4. 检查目标 Skill 的 frontmatter 字段是否符合本项目规则。
5. 检查 `scripts/` 是否会联网、写文件或执行高风险命令。
6. 只复制目标 Skill 的必要文件到 `.omnicrawl/skills/<skill-name>/`、`~/.omnicrawl/skills/<skill-name>/` 或 `$OMNICRAWL_ENTERPRISE_DIR/<skill-name>/`，不要把完整仓库、临时脚本或无关示例复制到正式目录。
7. 重启程序并执行 `/skills` 验证。
8. 交付说明中写明 Skill 名称、来源仓库或本地路径、来源分支或 commit、安装目录、核心文件验证结果；如排除过不匹配候选，也要说明排除原因。

## 6. 验证清单

安装后至少检查：

| 检查项 | 通过标准 |
|--------|----------|
| `/skills` 可见 | 列表中出现 Skill 名称、作用域和描述 |
| 手动调用 | `/skill:<name> 测试任务` 能加载该 Skill（状态行提示「已加载 Skill：<name>」） |
| 检索命中 | `skill_search(query="<任务关键词>")` 能在结果里看到该 Skill 的 `name` 与 `description`（`disable-model-invocation: true` 的技能仍会被检索出来，仅表示不自动加载） |
| 资源路径 | 正文中引用的 `references/`、`scripts/` 路径相对 `SKILL.md` 所在目录可解析 |
| 安全边界 | Skill 没有要求跳过用户确认或绕过工具安全限制 |

常见问题：

- `/skills` 看不到：检查目录层级是否是 `<skill-name>/SKILL.md`，或是否放错作用域；`/skills` 末尾的发现诊断会说明路径不存在、同名冲突或名称不合法。
- 名称不合法：改成 kebab-case，例如 `python-code-review`。
- 检索不到：优化 `description`，写清楚任务关键词和适用场景；必要时用 `scope` 收窄到实际安装的作用域。
- 只想手动触发：设置 `disable-model-invocation: true`。
- description 写多行：用 `description: >-` 块标量，不要写成一堆单行键。

## 7. 维护约定

- 项目专用 Skill 放 `.omnicrawl/skills/`，可随项目提交。
- 个人习惯类 Skill 放 `~/.omnicrawl/skills/`，不写入项目仓库。
- 修改 Skill 后用 `/skills` 和 `/skill:name` 做最小验证。
- 不在 Skill 中保存密钥、Token、私人路径或真实生产数据。
- 不让 Skill 承诺“自动安装依赖”“自动执行命令”；涉及安装、联网、删除、写入等操作仍必须走用户确认。
