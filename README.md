# Maestro-Agent

**A Rust-native AI desktop workbench — Tauri 2 + React 19 + Rust, no Electron.**

对话、工具调用循环、可视化规则编排与代码审查组织在可调整的三栏界面中；所有特权操作由 Rust 模式门禁（Plan/Code/Confirm/Auto）与审批卡片兜底。

> **开发阶段：Phase 3+。** 真实模型聊天、工具循环（Skill/MCP/子智能体）、架构沙盘规则编排、写入/命令审批已实现；部分界面为明确标注的 Mock 演示。

## 界面预览

| 会话工作台（含架构规则拦截） | 架构沙盘（规则编排） |
| --- | --- |
| ![会话工作台](artifacts/ui/maestro-workbench.png) | ![架构沙盘](artifacts/ui/maestro-sandbox.png) |
| **军团子沙盘（指挥→成员派发）** | **活动面板（用量与热力图）** |
| ![军团子沙盘](artifacts/ui/maestro-squad.png) | ![活动面板](artifacts/ui/maestro-activity.png) |

## 核心能力

| 能力 | 要点 |
| --- | --- |
| **架构沙盘（规则编排）** | React Flow 节点图取代 YAML/静态门禁：Trigger（modify/read/command/plan/any）→ Requirement/Restriction/扩展节点（Skill·MCP·插件，必选项要求真实调用）→ Action（Block/Warn/Remind + 自定义拦截语）。事前拦截、事后验收欠账（还清前其他实质操作被拦、Run 结束被追问）、多路 fail 汇入同一 Action 时逐条列出全部未满足项（merge 语义）。DAG 校验、项目+全局规则**双图合并生效**（同 id/同名军团项目覆盖全局，非整文件遮蔽）、`architecture_trace` 实时节点高亮；提示语留空自动按上游关卡派生、支持 `{call}`/`{target}` 占位符。`trigger/requirement|restriction --out/pass--> 子智能体/军团` 声明**派发义务**——命中触发链时须已真实 `spawn_subagent(type=名)`（spawn 自身满足不互锁），义务满足窗口可选 `run`（每 run 重派）/`session`（本会话一次即可）；`ask_user`/`spawn_subagent` 特殊通道同样过求值。节点可声明**严格委托（writeIsolation）**：命中修改触发链时父循环写调用一律拦截，实现只能整体委派军团/子智能体内部循环完成——验收覆盖真实写出的代码；派发结局按 clean/violated/failed 机器落库，验收未过驱动重派（封顶 2 次）否则收尾被追问，耗尽须如实上报工具栏 ⏸ **规则暂停**：运行态旁路全部求值与契约注入（不持久化、重启自动恢复），meta 行显示「⏸ 规则已暂停」徽标 |
| **子智能体装配** | 扩展节点 →「通过」出口 → 🤖 子智能体节点：声明 `spawn_subagent(type=…)` 时子循环获得的能力。必选绑定在子循环内强制真实调用（Skill 正文预注入 ≠ 已调用），未调完不能收尾，耗尽标注「装配违例」回父模型；可选只注入建议 |
| **智能体军团（子沙盘）** | 🏰 军团节点双击进入内部子沙盘（Houdini subnet）：成员「派发」出口连成「指挥→成员」树，扩展「装配」出口给单个成员授权。`spawn_subagent(type=军团名)` 两态展开——有指挥=指挥嵌套派发（必选成员未派被追问，耗尽标注「编排违例」），无指挥=全员并行合并结果；主图扩展连军团=全员共享授权，扩展「装配」连指挥则仅指挥生效。**新拖入军团自带骨架**（general 指挥→必选 explore 成员），预置「示例：调研军团」模板可一键生成可跑子图；成员不可再派军团；成员可配置 `stage`（1–99）与 `verdictGate` 组成系统强制的有序交付流水线——同阶段可并行，低阶段必选成员未完成/未 PASS 时高阶段派发会被拒绝，重跑低阶段会使高阶段结论失效，同一成员最多尝试 3 次，超限或门禁未过会写入显式「编排违例」而非死循环；预置「示例：交付军团」模板默认开启严格委托并自带修改触发器连线，可一键生成 coder→reviewer→tester |
| **Provider 聊天** | OpenAI 兼容/Anthropic SSE 统一适配；reasoning/content Rust 侧分类，经单一 `kernel-event` 通道下发（32ms 窗口合并同 key token，前端再按 40ms tick 合并调度——流式高峰期不饿死 invoke 与懒加载） |
| **计划审批闭环** | Plan 模式通过 `exit_plan_mode` 提交结构化计划卡；pending 卡提供「修改计划 / 实施计划」。修改会回到 Plan 发起只读修订并事务性失效旧草案，实施会批准计划、强制切到 Code 并自动发起可审计的实施 run；批准、失效或停止源 run 后，卡片在原时间线位置折叠为可展开摘要 |
| **任务计划可信度** | 步骤状态只信 `update_plan` 上报事实，run 完成不再自动补全剩余步骤；任务计划按 run 隔离，全部完成后隐藏卡片，避免把未验收工作显示成全完成 |
| **编辑补丁可靠性** | `apply_patch` 使用多级匹配（exact、弯引号、行号剥离、escape、缩进/块锚点），CRLF 仅用于匹配归一而写回保留原行尾；歧义拒绝写入，多 hunk 原子生效，审批预览/架构模拟与真实执行同语义 |
| **工具循环与审批** | `ToolRouter` 统一注册内置/MCP 工具；Plan 只读直放 + 白名单只读命令直放（≤4 段手工管道）（非白名单命令/非只读 MCP/写操作硬拒）、Code 对齐 ZCode 自主模式（写直接执行；命令三档分类——只读 argv 免审/未命中危险规则直接执行/命中挂起，嵌套 shell 一律询问）、Confirm 全审、Auto 放行；审批卡片支持 本次/批量/会话/始终 四级；拒绝原因回传模型。循环兜底：tool_calls 三形状回退捕获（delta/message/function_call + flat name）+ 丢碎片计数，空轮（零正文零调用）追问 ×2 后仍空以可见标记收尾不静默、写 `turn_empty` 审计；停滞检测——同名同参调用连续 3 次附警告 / 4–5 拦截不执行 / 6 次硬终止（`doom_abort` 审计，OpenCode DOOM 同口径）。主 Agent 无固定 model→tool→model 轮次硬上限，长任务由上下文压缩、取消、审批、超时与停滞检测兜底；子智能体显式 steps/tool_budget 仍有效。网络工具：`web_fetch`（30s/≤5 重定向/512KB 上限，HTML 提取剔 script/style，输出包不可信边界）与 `web_search`（BYO key Tavily/Brave，凭据复用 DPAPI 存储）属 `NetworkEgress` 第四效应——Plan 物理剥离、Code+Confirm 审批、Auto 放行；审批目标按 URL origin 粒度隔离。`grep_files` 正则语义 + 上下文行（0–5），非法正则报错回传模型可自修正。白名单含 Windows 原生只读程序（tasklist/systeminfo/netstat/find/fc/comp/ping/tracert/nslookup——远程查询标志天然拒收，`ping -t` 刻意排除），`ipconfig`/`arp` 写入形态逐标志判危险 |
| **命令执行保真** | 输出 head+tail 双端保留（首 32KiB 钉住 + 尾 32KiB 滚动窗，超限标注省略字节数——测试失败/编译错误/panic 栈都在尾部不再丢失）；首次超限完整输出落盘 `.maestro/tmp/exec-*.log` 并附 `read_file` 分页引用（7 天自动清理，落盘失败降级纯内存截断不毁命令）；后台任务终态主动注入下一轮（`【系统通知】`+输出尾部 500 字符，模型不再轮询 `task_output`，跨 run 存留由下个 run 接收）；`run_command` 支持 `workdir` 工作区内相对路径（`..`/绝对/不存在直接报错，深层 monorepo 免 `cd` 前缀） |
| **Skills / MCP / 命令** | `~/.maestro` + `<workspace>/.maestro` 双源（项目覆盖全局，项目源需显式信任工作区）；`load_skill` 真实加载；MCP stdio + HTTP/SSE 双传输（headers 支持 JSON 或逐行粘贴）、`mcp__server__tool` 注入、trust/readOnlyHint 门禁、每服务 `timeoutMs`、配置即自动启动（`disabled` 除外，单服务失败行内提示；子进程 PATH 去重归一防超长失效；启动恢复逐服务 `extensions_changed` 推送刷新，工作区切换幂等补恢复）；`/` 斜杠命令面板 |
| **子智能体** | `spawn_subagent` 子循环（内置 explore/general/coder/reviewer/tester + 自定义 `.maestro/agents`，frontmatter 支持 `tool_budget` 与 `command_mode`），独立 trace 面板可下钻/回看，超时/单独停止；`tools` 白名单是能力边界：空列表保持只读研究面，显式声明 `write_file/apply_patch` 的成员继承父会话文件写入与命令权限（Plan 仍物理剥离，Confirm/危险命令进入审批）；`run_command` 需单独声明，且 `command_mode: readonly` 时仅执行 Plan 式只读命令，`command_mode: parent` 才继承父会话命令模式但不开放写文件工具，第一版不开放非只读 MCP/网络/记忆写入与后台命令；审批按 run 串行排队并镜像到主时间线（带子智能体来源徽标），批审批不跨成员泄漏；read-before-write 按子智能体作用域隔离，同路径并行写经路径锁串行化，冲突显式失败而非静默覆盖；会话放行/始终允许仍按原有 session/规则作用域共享，不能越过 Plan/显式 deny/ask；轮次/预算留空无硬顶（模型自然收尾+上下文压缩续命，显式设值触发收尾轮）；静默看门狗首次重排队、连续二次诚实失败；并行派发逐完成发射；管理在「扩展 → 子智能体」，编辑/新建深链打开「设置 → 子智能体」单配置器；`~/.maestro/agents.json` 全局默认（模型/轮次/预算）——agent 字段留空即继承 |
| **附件与多模态** | 文件选择/剪贴板粘贴/拖拽三通道统一接入（图片/文本，20MiB 上限；文本 ≤64KB 内联），粘贴文本行为不受拦截。图片端到端多模态：超 1MiB 自动 canvas 缩放至 1568px 长边 + webp 重编码、vision 能力门控、Anthropic/OpenAI 双适配 base64 注入；随 run 持久化（重启不丢），历史回放保留最近 2 轮含图消息、更早降级为文本提示；已发送图片在消息内附件条标注解码尺寸+体积+「已注入模型上下文」回执（陈述注入事实，不承诺模型理解）；缩略图点击开 Dialog 灯箱看原图（待发送与已发送共用同一组件，一处生效）；缩略图保留完整点击热区、删除按钮独立悬浮，灯箱最大约 920px 并按比例完整容纳原图 |
| **停止与并行** | 前端乐观终结 + 迟到 token 丢弃；取消按 run_id 精确作用域（并行 run 互不误伤）。**并行 run**：内核 run 注册表/控制面/推理时间线/read-before-write 印章全部按 run_id 键控，同会话内允许多个并发 run（上限 8）；composer「并行新任务」开关开启后提交不再插话而是并行启动，跨会话并行天然成立。**运行中插话（steering）**：run 活动期输入保持可发送——提交即时注入下一轮上下文（`【用户插话】`user 消息，经 `run_messages` 自动持久化回放），时间线渲染为带「插话」徽标的用户气泡；steer 目标为本会话最新活动 run |
| **权限策略 v2** | opencode 风格有序规则引擎（`{action, resource, effect}`、最后匹配优先、通配符）：deny 全模式物理生效、ask 在 Code/Auto 也强制审批、allow 只免审批永不升格 Plan 物理剥离；三层叠加——全局 `~/.maestro/permissions.json` + 项目 `.maestro/permissions.json`（纳入工作区信任门，克隆不自动授权）+ 审批派生规则（收窄至 program+subcommand 级前缀）；审批规则面板按来源分组管理 |
| **生命周期钩子** | Claude Code 兼容的 hook 系统：五个事件（PreToolUse/PostToolUse/UserPromptSubmit/SessionStart/Stop）触发用户 shell 命令——事件 JSON 走 stdin、exit 2 阻断（stderr 回灌模型）、stdout 支持 `{"additionalContext":...}`/`{"decision":"block"}` 结构化决策；双层配置（全局 `~/.maestro/hooks.json` + 项目 `.maestro/hooks.json`，项目层纳入工作区信任门）；hook 失败 fail-open 不拖死主流程；Stop 阻断强制续跑限 3 次防死锁；设置面板可视化编辑 + 合成输入测试 + 审计抽屉 |
| **自动任务** | 应用内嵌调度器驱动既有内核（ZCode 同构）：结构化规则（一次性/间隔/每日/工作日/每周/每月）+ 完整 cron 表达式（croner）；每次运行新会话并打标归档；任务级 mode/模型快照与 per-run workspace 隔离（并行内核承载）；每任务并发闸（进行中不重入不排队）；启动失败退避 30s-4m、连续 5 次转 failure 可一键重启；窗口关闭期间不触发，错过窗口启动时补记 skipped 不补跑；审批语义随 mode——Confirm/Plan 的审批卡在 UI 可见可干预；列表/编辑器（cron 校验+触发预览）/详情历史/四模板全可视化 |
| **无头 CLI** | 统一二进制分发：无参数走桌面、带子命令走 headless——`maestro run --prompt "..."`（stdin/`--session` 续写/`--mode`/`--json` JSONL 事件流/`--base-url`/`--model`）、`maestro doctor`；与桌面共享内核/SQLite/DPAPI 凭据（CLI 会话桌面可见）；无审批客户端时 RequireApproval 自动拒绝不悬挂；退出码 0/1/2/64；Windows AttachConsole 挂接父终端 |
| **执行时间线** | reasoning/工具/过程说明按真实事件顺序进入统一工作折叠区，终态只把最后一段正文提取为最终回复；完成后自动折叠、摘要行仅一条分割线，折叠时明细 DOM 不挂载。思考段在正文/插话开始时被原子封口，已结束思考默认折叠为 `思考 · N 秒`；running 块 markdown 用 `useDeferredValue`，陈旧帧不重解析 |
| **会话分支** | 终态用户轮次提供「从此处分叉」；后端只追加 branch lineage、不复制 run/消息/文件，未命名分支自动从 fork 点意图派生短名称，UI 创建后立即切换到新分支；单分支会话不显示分支控件。context strip 显示当前分支并提供树状只读关系（父分支、fork run）；切换分支只改变对话上下文投影，不回滚或隔离工作区文件。运行中禁止 fork/switch；Agent 可经 request_branch_fork 自主分叉——run 安全结束后执行 fork+switch 并提示，子代理无权调用；兄弟分支 compaction 不参与当前投影。rename/archive、完整分支图仍未实现 |

| **Activity 仪表盘** | 本地时区日切用量热力图 + 模型维度用量/趋势（Anthropic cache token 计入），项目作用域切换（含「无项目」视图），7/30 天窗口 |
| **会话与项目** | SQLite 持久化（专用 OS 线程 + 有界 mpsc，audit 已建索引）；多项目分组、归档/删除级联、异常中断恢复 |
| **变更卡 / 撤销** | 轮级变更卡嵌入各自对话轮次，跨轮保留、撤销明确绑定所属 run；右侧变更默认「最新一轮」（当前 running run 或当前会话 id 最大 terminal run，无变更也不回退旧轮），可显式切「会话累计」净合并视图。逐轮卡「审查」始终打开该 run 的 before/after 快照；preview(safe/unsafe) → apply 只回退安全文件。有变更的完成轮次由后台 LLM 任务生成三段式白话变更说明（总览/逐文件/影响面），pending→done|failed 经 `change_narrative_ready` 事件定点刷新，失败只进 audit |
| **项目记忆** | 跨会话持久记忆（设置 → 记忆开启）：`~/.maestro/memory/projects/<slug>-<hash>/` 一文件一事实（user/feedback/project/reference 四类）+ `MEMORY.md` 索引由 Rust 重建自愈；`list_memory`/`read_memory` 只读 Plan 合法，`save_memory`/`forget_memory` 在 Plan 物理剥离；kebab-case 名参数化杜绝目录逃逸。成功非 Plan 轮次后后台**自动抽取**（本轮已自行写记忆则跳过；单并发+合并+三连失败熔断）；设置页含开关、工作区选择器、可搜索文件列表与行内只读预览，删除项目连带清理记忆目录 |
| **上下文装配** | 系统提示词分 stable/dynamic 两层：stable 段 = 身份+安全条款、模式政策、行为规范（查证不臆造/危险动作先确认/如实汇报/专用工具优先）、语气（默认中文、`path:line` 引用）；dynamic 段每轮重建——`# 项目指令`读工作区 `AGENT.md`→`AGENTS.md`→`CLAUDE.md` 首个命中（OVERRIDE 声明），`# 环境`快照工作区/平台/真实 shell/模型/日期/git 分支+未提交数（失败静默省略） |
| **IDE 工作台** | 三栏可拖拽（rAF + CSS 变量），左侧会话面板可折叠——brand 行按钮/`Ctrl/Cmd+B`/命令面板三通道，折叠为 44px 图标轨道——六个核心导航项（会话/自动任务/应用/扩展/架构沙盘/活动）+ 设置常驻可点，会话图标点击连带展开、应用保留弹层启动器，显隐跨重启记忆、拖宽记忆互不影响；项目树行用 Folder/FolderOpen 文件夹图标表达折叠态（不再使用三角箭头，`aria-expanded` 语义不变）；右侧 文件/变更/任务/子智能体/浏览器/Git 可开合 Tab；`Ctrl/Cmd+K` 命令面板；Explorer Shiki 预览（只读限界 + in-flight 去重）。浏览器 Tab 整幅 iframe 预览 dev server（URL 按项目持久化；元素选取/截图回灌属 P2） |
| **Git 只读感知** | git CLI porcelain v2 机器解析（非 repo 结构化占位、git 缺失可区分；cwd 后端解析无注入面）；面板四来源——未暂存/已暂存/与上游分支对比/commit 历史（refs 徽章+详情+逐文件 diff+分页），diff 懒加载展开、512KB 截断与二进制检测；分支徽章（ahead/behind）进文件面板头部、点击直达；与文件树共用 workspaceTick 节拍自动刷新。写操作（commit/push）明确不做——变更管理走快照制变更卡双轨 |
| **应用连接器（Trello）** | 「应用」工作区连接外部 SaaS 只读同步：Trello API Key/Token 先在后端验证再以 DPAPI 保护存储（明文不入库/日志/前端）；看板多选（≤10）按 15–300s（默认 30s）轮询增量拉取列表/卡片/评论/附件/徽标入本地 SQLite，连接可停用/删除、支持手动立即同步；卡片只读浏览含描述/标签/到期/评论/附件/清单徽标——不会在 Trello 创建或修改任何内容 |

## 快速开始

前端仅预览（无需 Rust/Key）：

```powershell
corepack.cmd enable pnpm && pnpm.cmd install --frozen-lockfile
pnpm.cmd dev:ui        # → http://127.0.0.1:1420/?preview=1
```

桌面客户端（需 Rust MSVC + VS C++ Build Tools + WebView2）：

```powershell
pnpm.cmd tauri dev     # 启动后 Settings → Models 填 Provider/Key/Model
```

## 安全边界

- API Key 走 Windows DPAPI，不落地 localStorage/数据库
白名单只读命令免审批直放（严格 argv 解析+无 shell，≤4 段手工管道）；`.maestro/` 项目扩展未信任不注入
- Workspace 读取限界（路径/链接/扫描预算），敏感文件 denylist（`.env`/私钥/`.ssh` 等）对模型一律拒绝
- `run_command` 风险分类器为尽力拦截而非安全边界：嵌套 shell/执行器一律询问，未命中规则经平台 shell 直跑

## 架构

```text
React 19 + TS + Vite + Tailwind 4
  components(dumb) ← hooks ← zustand stores ← api/(唯一 IPC 边界)
                    │ invoke + 单 kernel-event 通道
                    ▼
commands/(透传) → services/(kernel·agent_loop·tool_router·extensions)
  → adapters/(llm·mcp·fs·skills·db·web·search·git) → domain/(纯类型与策略)
```

| 路径 | 职责 |
| --- | --- |
| `src/api/` | 唯一 invoke/listen 边界与 wire 类型 |
| `src/stores/` | `useKernelStore`/`useWorkspaceStore` |
| `src/lib/` | `conversation.ts`/`architectureGraph.ts`/`streamMerge.ts` 纯函数 |
| `src/components/` | dumb 组件（ChatStream/Workbench/ArchitectureSandbox…） |
| `src-tauri/src/commands/` | IPC 接口层（含 `debug_assertions` 注入面） |
| `src-tauri/src/services/` | kernel 生命周期、agent_loop ReAct、tool_router、architecture |
| `src-tauri/src/adapters/` | llm/mcp/fs/skills/db（SQLite 线程+迁移 v20）/web/search/git |
| `src-tauri/src/domain/` | 纯类型：session/plan/metrics/architecture/policy/event |

## 测试与构建

```powershell
pnpm.cmd build && pnpm.cmd test            # 前端构建 + vitest
cargo test --workspace                     # Rust 单测（db/architecture/kernel…）
node scripts/e2e-preview.mjs               # ?preview=1 Chromium 冒烟
node scripts/e2e-desktop.mjs               # 真实 exe + WebDriver（含流式洪水回归）
cargo build --features tauri/test          # e2e-desktop 前置
```

本地一键门禁（与 GitHub Actions 同构，自动引导 MSVC 环境）：`corepack pnpm verify:fast`（仅前端）/ `verify`（前端测试+构建、clippy、cargo test、cargo build+headless CLI 冒烟、preview e2e）/ `verify:desktop`（追加 tauri/test 特性构建+真实 IPC 桌面 e2e）。注意 `pnpm ci` 命中 pnpm 内置安装命令而非门禁。

## 文档

- [核心交互与模型能力](docs/core-interactions.md)
- [流式协议](docs/llm-streaming.md) · [工作区文件边界](docs/workspace-filesystem.md) · [UI 规范](docs/ui-redesign.md)

## Roadmap

- Activity 费用估算、完整 i18n
