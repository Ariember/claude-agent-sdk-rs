# Claude Agent SDK for Rust（非官方）

通过 Tokio 启动本机 `claude` 子进程，在 stdin 和 stdout 之间双向传输 NDJSON。SDK 使用原生 Rust，禁止 unsafe 代码，无需 Python、Node.js 桥接或自定义 FFI。使用原生 Claude Code 安装包时，运行程序只需本地 CLI 和 Rust 构建产物。

本项目独立维护，与 Anthropic 无隶属关系。**项目不捆绑或自动下载 CLI，已验证兼容 Claude Code `2.1.358`**（Windows、Rust `1.95.0`）。本机运行时请单独安装该版本，通过 PATH 或 `cli_path` 指定。其他版本未验证。离线测试不需要安装 Claude 或配置账号。

## 接入

在项目的 `Cargo.toml` 中添加以下依赖。Cargo 包名是 `claude-agent-sdk-stdio`，代码中导入 `claude_agent_sdk`。

```toml
[dependencies]
claude-agent-sdk = { package = "claude-agent-sdk-stdio", version = "0.1.0" }
futures-util = "0.3"
serde_json = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

本地开发时，可将上面的 `version = "0.1.0"` 换成 `path = "../claude agent sdk rs"`，按实际目录调整路径。

真实查询沿用 CLI 的认证和计费配置。先在可信目录确认 `claude --version` 可用。CLI 的非交互模式会跳过工作区信任对话框，请为不可信输入限制工具、工作目录和环境变量。

## 单次查询

`query` 启动独立进程并返回可直接调用 `.next().await` 的流。普通单条提示在本轮 `result` 到达时开始关闭 stdin。注册审批、Hook、交互请求或进程内 MCP 回调后，查询会保持输入，等待已知的后台代理结束和会话空闲。请把流读完，以便发现结果之后的退出错误。

```rust,no_run
use claude_agent_sdk::{ClaudeOptions, Message, query};
use futures_util::StreamExt;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = ClaudeOptions::builder()
        .tools(Vec::<String>::new())
        .strict_mcp_config(true)
        .no_session_persistence(true)
        .build();
    let mut stream = query("用一句话解释 Future。", options).await?;
    while let Some(item) = stream.next().await {
        if let Message::Result(turn) = item? {
            if turn.is_error {
                return Err("Claude 本轮执行失败".into());
            }
            println!("{}", turn.result.ok_or("缺少文本结果")?);
        }
    }
    Ok(())
}
```

需要逐段显示文字时，启用 `.include_partial_messages(true)` 并读取 `Message::StreamEvent(event)` 的 `event.text_delta()`。同一段文字也会出现在完整的 `assistant` 和最终 `result` 中。示例 `examples/query.rs` 演示了如何避免重复打印。

### 异步输入与后台任务

`query_stream(prompts, options)` 等价于 `query(QueryInput::stream(prompts), options)`。输入可以是字符串、内容块或 `UserMessage`。有错误的输入源用 `QueryInput::try_stream`，流中的错误会终止查询。消费输出时同步推进输入，输入流必须结束才能正常关闭。CLI 可能合并多条提示，SDK 会用消息 UUID 关联结果。旧 CLI 缺少关联字段时按用户发起的结果逐条匹配。输入源暂停时仍会交付输出、协议错误和退出状态。空流可用于继续已在执行的恢复任务，空闲时关闭输入并读完剩余消息。

```rust,no_run
use claude_agent_sdk::{ClaudeOptions, Message, QueryInput, prewarm};
use futures_util::{StreamExt, stream};

# async fn run() -> claude_agent_sdk::Result<()> {
let options = ClaudeOptions::builder()
    .verbatim_prompts(true)
    .wait_for_background_agents(true)
    .build();
let warm = prewarm(options).await?;
let prompts = stream::iter(["检查接口兼容性", "重点检查 @config 的处理方式"]);
let mut output = warm.query(QueryInput::stream(prompts)).await?;
while let Some(item) = output.next().await {
    if let Message::Result(turn) = item? {
        println!("本轮失败 = {}", turn.is_error);
    }
}
# Ok(())
# }
```

- `prewarm` 提前启动并完成初始化，之后用 `warm.query(...)` 或 `warm.into_client()` 接管同一连接。未使用时直接丢弃会回收连接。
- 需要一边迭代一边追加提示时，使用 `let mut run = query_controlled("开始", options).await?;` 或 `warm.query_controlled(...)`。用 `run.next().await` 读消息，收到结果后可继续 `run.send_message("继续").await?`。并发控制使用 `let handle = run.client();`，例如在另一个任务中调用 `handle.interrupt().await?`。输入流结束后连接仍保持开放，最后调用 `run.close().await?`。
- 需要在领取时选择目录可用实验性的 `prewarm_spare(options).await?.claim(cwd, ClaimOptions::default()).await?`。领取只执行一次，可指定权限模式、模型、追加提示词等。要求 CLI 支持 `--await-claim`，仅用于无外部存储的新会话。
- `spare.claim_with_receipt(cwd, options).await?` 返回预热客户端与 `ClaimReceipt`，包含目录、会话 ID、停放时长、SDK MCP 就绪状态和原始初始化信息。可在领取前取得 `let exited = spare.exited();`，领取后仍可独立等待 `exited.await?`，监听不会阻止进程回收。
- 每次最多保留 64 条未确认的输入，与 [CLI 结果中的 UUID 列表上限](https://code.claude.com/docs/en/agent-sdk/typescript#user_message_uuids)一致。CLI 报告 `command_lifecycle` 丢弃或取消后，无需为该输入再等一条结果。`ResultMessage.user_message_uuids` 保留本轮确认的 UUID 列表。
- `wait_for_background_agents(true)` 让 `query` 和 `receive_response()` 等待本地子代理、工作流以及主会话的后续响应。可能收到多条 `result`。仅当 `task_started` 明确报告 `local_agent` 或 `local_workflow` 时暂停轮间计时，终态由 `task_notification` 或 `task_updated` 确认。`list_background_tasks()` 展示 CLI 最近一次快照。快照和缺少任务类型的启动通知都不会暂停计时。
- `wait_for_background_tasks(true)` 同时等待命令、监视器和快照中非驻留的任务，包括重连后仅在快照中出现的代理。两种等待方式以后设置的为准。可用 `stop_task` 停止任务，或用 Tokio 的 `timeout` 限制整段操作。
- 传输没有报告会话状态且首个结果到达时仍有在途代理，双向查询会在代理结束后继续开放输入，供父代理的后续轮次调用审批、Hook 或 MCP。没有在途代理的下一条结果、会话空闲、EOF 或轮间等待到期均可结束等待。
- `background_wait_ceiling(Duration::from_secs(30))` 限制收到结果后等待下一轮的时间。默认读取子进程环境的 `CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS`，缺失或格式错误时用 10 分钟，最大值为 2,147,483,647 毫秒。显式设置接受该范围内的整毫秒，优先于环境变量，零关闭此上限。自定义传输仅设置 SDK 侧计时。
- 每次收到结果、轮间重新进入 `running` 或最后一个已知本地代理结束时重新计时。主轮执行、等待审批或交互（`requires_action`）、本地代理或工作流运行时暂停。若后续轮次先报 `idle`，最多再等 5 秒接收迟到的结果，已启用的更短上限优先。达到上限后 `receive_response()` 结束本次读取，`query` 在输入结束且没有待答提示时关闭 stdin 并读到 EOF。显式 `idle_timeout` 仍会独立报错。

## 多轮会话

`ClaudeClient` 的克隆共享进程、上下文和一个按序消费的消息队列。建议由一个消费者读消息，每轮收到结果后再发下一条用户消息。等待输出时，其他任务仍可调用 `interrupt()`、`set_model()`、`reset_model()` 和 `set_permission_mode()`。

```rust,no_run
use claude_agent_sdk::{ClaudeClient, ClaudeOptions, Message, PermissionMode};
use futures_util::StreamExt;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = ClaudeClient::connect(ClaudeOptions::default()).await?;
    client.set_permission_mode(PermissionMode::Plan).await?;
    for prompt in ["记住代号蓝鲸。", "刚才的代号是什么？"] {
        client.send_message(prompt).await?;
        let mut turn = client.receive_response();
        while let Some(item) = turn.next().await {
            if let Message::Result(result) = item? {
                if result.is_error {
                    return Err("本轮失败".into());
                }
                println!("{}", result.result.ok_or("缺少文本结果")?);
            }
        }
    }
    client.close().await?;
    Ok(())
}
```

- `send_message` 接受字符串或 `Vec<ContentBlock>`，写入并刷新后返回。
- `send_user_message` 可以指定提示的 UUID 和会话标识。默认生成 UUID。
- `receive_response()` 默认读到下一条 `result`。未到达响应结束位置就遇到 EOF 会返回 `Error::MissingResult`。
- `receive_messages()` 跨轮读取，直到连接结束。`next_message().await` 每次只读一个消息。
- `interrupt()` 等待 CLI 确认中断。本轮剩余消息仍在队列中。确认后只收到 `idle` 时，没有待答提示就结束响应，有正在中断的提示则给迟到结果留出上述宽限期。SDK 不会构造成功结果。若只中止读取，CLI 仍可能继续生成。
- `interrupt_with_receipt(true)` 同时请求取消队列，可检查 `still_queued` 和 `cancelled`。回执中仍排队的提示会保留。旧版 CLI 可能只返回 `None`，不能据此判断哪些输入可重发。
- 交互式宿主若已提供单独停止任务的操作，可在首次连接前设置 `.per_task_stop_affordance(true)`。输入保持开放时，`interrupt()` 中断主轮并保留后台代理和工作流，用 `client.stop_task(task_id).await?` 逐个停止。默认关闭。多个宿主共享 CLI 时以首个宿主的声明为准，关闭输入后 CLI 仍可清理任务。
- `close().await` 可重复调用。丢弃最后一个客户端或未读完的单次查询流会触发子进程回收。

### 重连与待处理请求

传输仍可用时，调用 `client.reinitialize().await?` 刷新能力并重新分发 CLI 列出的待处理请求。原始 `initialize_response()` 保留启动快照，类型化查询读取最近一次成功初始化的数据。

远端可能忽略重复注册的普通 Hook。这时待审批仍会重放，可检查 `client.hooks_applied()?`，旧版对端可能没有回执。首次注册被拒绝、阻断式 Hook 被拒绝或对端未确认支持失败阻断时，初始化会报错。

旧连接已收到 EOF、报告进程退出或完成关闭后，用 `let client = client.reconnect().await?;` 建立新连接。旧客户端及其克隆保持断开。每条连接只能成功替换一次，失败后可以再次尝试。SDK 复用启动配置和已注册的回调，不重发用户输入或运行时控制请求。

- 本机重连按已知会话 UUID 恢复持久化记录，重连时不会再次分支或截断会话。无可用 UUID、关闭持久化或使用已领取的 spare 进程时，重连会报错。新进程只能恢复已保存的历史。
- 自定义传输会再次调用原工厂，工厂负责接回同一远端会话。对端可在初始化响应中重放待审批、用户对话和 MCP 交互请求。SDK 按请求 ID 跳过仍在处理的重复回调。对于已完成的回调，可用 `ToolPermissionRequest::request_id()`、`UserDialogRequest.request_id` 或 `ElicitationRequest::request_id()` 避免重复产生副作用。
- 用 `on_user_dialog(kinds, callback)` 声明应用能显示的对话类型。回调根据 `dialog_kind` 和 `payload` 返回 `UserDialogResult::Completed { result }` 或 `UserDialogResult::Cancelled`。未声明的类型交由其他已连接客户端处理。

## 权限、Hook 和 MCP

省略 `tools` 时不传 `--tools`。`.tools(ToolsPreset::ClaudeCode)` 显式传入 `--tools=default`，对应配置 `{"type":"preset","preset":"claude_code"}`。也可用 `.tools(["Read", "Glob"])` 指定列表，或用 `.tools(Vec::<String>::new())` 禁用全部内置工具。多次设置以最后一次为准。工具选择与审批规则分开配置。

`can_use_tool` 接收 CLI 转交的审批请求。已被权限规则或模式自动批准的调用可能不会触发审批。需要在工具运行前检查时，注册 `PreToolUse`，并用 `HookOutput::ask` 显式要求审批，或用 `HookOutput::deny` 拦截。

`hook_with_policy(event, matcher, timeout, HookFailure::Block, callback)` 接受返回 `Result<HookOutput>` 的异步回调。回调失败、超时或 panic 时向 CLI 报错，并要求 CLI 阻断对应操作。CLI 未声明支持或拒绝注册时，连接失败。原有 Hook 接口保留 CLI 的默认失败策略。

**不要把 SDK Hook 和精简模式一起用。** 本机 Claude Code `2.1.358` 在 `--bare` 下会确认注册成功，实际运行工具时却跳过回调。SDK 对 Hook 与 `.bare(true)` 或 [`CLAUDE_CODE_SIMPLE=1`](https://code.claude.com/docs/en/env-vars) 的组合返回 `Error::InvalidOption`。如果父进程带有这个变量，可调用 `.env_remove("CLAUDE_CODE_SIMPLE")`。

```rust
use claude_agent_sdk::{ClaudeOptions, HookEvent, HookOutput, PermissionDecision};

let options = ClaudeOptions::builder()
    .tools(["Read"])
    .hook(HookEvent::PreToolUse, Some("Read"), |_| async {
        HookOutput::ask("需要确认读取范围")
    })
    .can_use_tool(|request| async move {
        if request.tool_name == "Read" && request.input["file_path"] == "README.md" {
            PermissionDecision::allow()
        } else {
            PermissionDecision::deny("示例只允许指定的文件")
        }
    })
    .build();
```

- `PermissionDecision::allow()` 保留原参数。`allow_with_input` 接受完整替换对象，`deny_and_interrupt` 拒绝并请求停止本轮。`examples/permissions.rs` 演示了路径检查和修改读取行数。
- `.permission_prompts(PermissionPrompts::None)` 适用于无人值守运行。CLI 仍执行权限规则、Hook 和自动判定，需要人工批准时直接拒绝，不调用 `can_use_tool`。默认的 `PermissionPrompts::Host` 由宿主处理审批。
- `.tool_aliases([("Bash", "mcp__workspace__bash")])` 将模型发出的工具名重定向到指定工具。别名只解析一次，不授予权限。限制 CLI 内部直接调用时仍需配置 `disallowed_tools`。
- 审批回调可读取 `mcp_server`、`matched_ask_rule`、`classifier_approvable`、`default_to_no` 等字段，并通过 `.with_classification(PermissionDecisionClassification::Config)` 标注由宿主策略决定的结果。SDK 会回传原请求的工具调用 ID。
- `hook(event, matcher, callback)` 可以多次注册。CLI 负责匹配。回调返回 `HookOutput`，支持阻断、补充上下文及修改输入。CLI 取消反向请求时，SDK 丢弃对应 future，已发生的外部副作用无法回滚。
- `mcp_server(name, callback)` 为进程内 SDK MCP 服务路由原始 JSON-RPC 消息。回调返回 `Ok(Some(reply))`，通知可以返回 `Ok(None)`。服务负责实现初始化、工具发现和执行等 MCP 方法。

### 权限规则和启动时的外部服务

用 `ToolPermissionRequest::typed_permission_suggestions()` 读取权限建议，未知类型保留原始字段。只接受已知类型时可用 `permission_updates()`。审批方应逐项核对工具、规则和作用域。通过 `PermissionDecision::allow_with_permissions` 或 `allow_with_input_and_permissions` 返回 `PermissionUpdate`，支持增删或替换规则、切换权限模式、增删目录。CLI 根据 `PermissionUpdateDestination` 应用或保存规则，`Session` 仅本次会话有效，`UserSettings`、`ProjectSettings`、`LocalSettings` 分别写入用户、共享项目和本机项目设置，`CliArg` 指定命令行作用域。

`external_mcp_server(name, config)` 支持 `McpServerConfig` 的 `Stdio`、`Http` 和 `Sse`，可与 `sdk_mcp_server`、`mcp_config_file(path)` 同时使用。文件路径相对 CLI 工作目录解析。请使用不同的服务名，并用 `get_mcp_status()` 检查连接。只加载可信的配置与命令。

- 本地启动默认通过临时文件传递外部服务配置。使用 `mcp_servers_delivery(McpServersDelivery::Initialize)` 时通过 stdin 下发，首次启动须收到 `mcp_servers_applied: true`。这只表示配置已接收，连接状态仍需单独查询。
- 启动和动态配置均支持 `config.with_timeout(Duration::from_secs(30)).with_always_load(true)`。超时按单次工具调用计算，接受 1000 至 2147483647 整毫秒。常驻工具会增加初始提示的开销。
- 同一连接的同一进程内服务会拒绝仍在处理的重复 JSON-RPC 请求 ID。`notifications/cancelled` 按内层 `requestId` 取消异步调用，已完成的外部写入无法撤销。

### 强类型 Hook 与超时

`typed_hook` 的第三个参数是此匹配器的超时，`None` 沿用 `callback_timeout`。保留原始请求时可用 `hook_with_timeout` 和 `request.typed_input()?`。SDK 识别 35 种事件，未知事件进入 `HookInput::Unknown`，已知事件格式错误会拒绝调用。具体可触发的事件取决于 CLI 版本。

`PostToolBatchHookInput::tool_calls()` 和 `InterruptHookInput::source()` 同时支持新旧字段名。中断事件还可读取 `reason` 和 `via`。

```rust
use claude_agent_sdk::{ClaudeOptions, HookEvent, HookInput, HookOutput};
use std::time::Duration;

let options = ClaudeOptions::builder()
    .callback_timeout(Duration::from_secs(30))
    .typed_hook(HookEvent::PreToolUse, Some("Write"), Some(Duration::from_secs(3)),
        |input| async move {
            match input {
                HookInput::PreToolUse(tool) if tool.tool_name == "Write" =>
                    HookOutput::deny("此会话只读"),
                _ => HookOutput::default(),
            }
        })
    .build();
```

超时会丢弃异步回调并向 CLI 返回控制错误。回调中的阻塞代码无法抢占，已发生的副作用也无法撤销。权限边界仍应由工具规则和运行环境保证。

## 代理、Skills 和启动配置

用 `define_agent` 逐个注册或用 `agents` 批量设置。定义随初始化请求写入 stdin。单个会话可用 `agent(name)` 指定主代理，给主代理开放 `Agent` 工具后可以委派子任务。`forward_subagent_text(true)` 将子代理文本转发到带有 `parent_tool_use_id` 的消息。

`AgentDefinition` 支持 `omit_claude_md`、`auto_compact_window`、`observer`、`observer_message` 和 `Effort::Numeric(20)`。从 JSON 加载时使用 camelCase，未知字段会报错。主会话的推理强度仍使用命名等级。

独立任务使用 `run_agents`。下例最多同时启动两个进程，按输入下标区分结果。每个进程单独计费和限制预算，单个任务出错后可以继续读其他任务。不要在共享配置里指定主代理、会话 ID 或恢复选项。

```rust,no_run
use claude_agent_sdk::{AgentDefinition, AgentTask, ClaudeOptions, Message, run_agents};
use futures_util::StreamExt;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = ClaudeOptions::builder()
        .define_agent("review", AgentDefinition::new("审查代码", "只读检查错误处理"))
        .define_agent("docs", AgentDefinition::new("核对文档", "核对示例与 API"))
        .tools(["Read", "Glob", "Grep"])
        .max_turns(4)
        .build();
    let tasks = [AgentTask::new("review", "检查 src/client.rs"),
                 AgentTask::new("docs", "检查 README.md")];
    let mut stream = run_agents(tasks, options, 2)?;
    while let Some(event) = stream.next().await {
        match event.message {
            Ok(Message::Result(r)) => println!("任务 {} 失败标记 {}", event.index, r.is_error),
            Err(e) => eprintln!("任务 {} 出错 {}", event.index, e),
            _ => {}
        }
    }
    Ok(())
}
```

- **默认使用本机 Claude Code 的完整官方预设**。调用 `minimal_system_prompt()` 可切换为官方 Agent SDK 的最小提示词，等价于 `system_prompt("")`。使用 `system_prompt("…")` 自定义提示词，或用 `append_system_prompt("…")` 在当前提示词后追加指令。
- `claude_code_preset()` 可恢复完整预设。只有完整预设支持 `exclude_dynamic_sections(true)`。支持快照的 CLI 可用 `system_prompt_snapshot(false)` 请求每次重新渲染。
- `system_prompt_blocks(["固定规则", SYSTEM_PROMPT_DYNAMIC_BOUNDARY, "本次会话的上下文"])` 通过初始化请求发送分块提示词。可选的分界标记独占一项，最多出现一次，后面的内容排除在跨会话共享缓存前缀之外。也可用 `system_prompt_file(path)` 让 CLI 从文件读取提示词。预设、文本、数组和文件以后设置的为准，都能配合 `append_system_prompt`。
- `settings(json)` 和 `managed_settings(json)` 默认通过命令行传递，内容可能对本机其他用户可见。涉及敏感配置时请使用 `settings_delivery(SettingsDelivery::Initialize)`，SDK 通过 stdin 传递并要求 CLI 确认。
- `sandbox.network.deny` 可同时包含域名和结构化规则。使用 `SandboxNetworkDeny` 传入路径、写入限制、条件及例外。规则由 CLI 执行。
- `settings_file(path)` 与内联 `settings` 互斥。单独使用时传入文件路径，与 `sandbox` 同用时 SDK 按 CLI 工作目录读取 UTF-8 JSON 对象，保留以文件目录为基准的权限和沙箱路径，合并后默认通过 stdin 发送。显式选择 `SettingsDelivery::Argv` 会把文件内容放入命令行。源文件保持不变，加入沙箱禁止写入列表，非绕过权限模式下还要求编辑审批。读取或解析失败会终止启动。
- `skills(["report", "plugin:review"])` 通过初始化请求过滤主会话中的技能，并添加相应的 `Skill(name)` 允许规则。显式空列表过滤全部技能，省略时不筛选。`all_skills()` 允许全部已发现的技能。默认从用户和项目配置发现技能，显式 `setting_sources` 优先。限制内置工具时记得包含 `Skill`。
- `plugin_dir(path)` 可多次加载可信本地插件目录或 zip。`add_dir(path)` 允许 CLI 访问额外目录。插件可执行代码，请核对来源。
- `sandbox(SandboxSettings::enabled())` 请求启用 CLI 沙箱，默认要求启动成功，保留 Bash 审批。网络和文件系统规则通过 `SandboxNetworkConfig`、`SandboxFilesystemConfig` 设置。合并时累加拒绝列表和凭据条目，显式白名单替换旧值。新增读取限制会清理冲突的继承放行项，收紧域名规则会移除未显式保留的代理端口。支持 `credentials` 和 `network.tls_terminate`。实际隔离取决于 CLI 和操作系统，见[沙箱说明](https://code.claude.com/docs/en/sandboxing)。
- `fallback_model("sonnet,haiku")` 指定顺序备用模型，`task_budget(12000)` 提示支持的模型安排任务 Token 用量，费用上限另用 `max_budget_usd`。`betas(["context-1m-2025-08-07"])` 请求服务端支持的 Beta 功能。

## 进程内工具与结构化输出

审批由 `can_use_tool` 或 `permission_prompt_tool_name` 指定的 MCP 工具处理，二者互斥。只有人工处理审批时才应打开 `ask_when_auto_mode_cannot_check(true)`，回调可检查 `auto_mode_unchecked`。用 `on_elicitation` 响应 Hook 未处理的交互请求。

`McpServer::tool_with_options` 可指定注解、搜索提示、输出 Schema 和权限策略。进程内工具可用 `always_ask_tool`、`always_deny_tool`，动态更新用 `McpServerConfig::with_tool_policies`。策略由 CLI 执行。结构化结果用 `McpToolResult::structured` 或 `with_structured_content`。

用 `McpServer::tool` 注册异步函数，再用 `sdk_mcp_server` 加入会话。SDK 负责协商 MCP 版本、列举工具、校验参数并分发调用。下面只开放一个 Rust 工具和 CLI 的结构化输出工具。

```rust,no_run
use claude_agent_sdk::{ClaudeOptions, Effort, McpServer, McpToolResult, Message,
    ThinkingConfig, ThinkingDisplay, query};
use futures_util::StreamExt;
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let server = McpServer::new("demo", "1.0")?.tool(
        "length", "统计 Unicode 字符数",
        json!({
            "type": "object", "properties": {"text": {"type": "string"}},
            "required": ["text"], "additionalProperties": false
        }),
        |args| async move {
            let text = args["text"].as_str().ok_or(
                claude_agent_sdk::Error::InvalidOption("missing text")
            )?;
            Ok(McpToolResult::text(text.chars().count().to_string()))
        },
    )?;
    let options = ClaudeOptions::builder()
        .strict_mcp_config(true)
        .tools(Vec::<String>::new())
        .sdk_mcp_server(server)
        .allowed_tools(["mcp__demo__length", "StructuredOutput"])
        .json_schema(json!({
            "type": "object", "properties": {"count": {"type": "integer"}},
            "required": ["count"], "additionalProperties": false
        }))
        .max_budget_usd(0.25)
        .thinking(ThinkingConfig::Adaptive)
        .thinking_display(ThinkingDisplay::Summarized)
        .effort(Effort::Low)
        .max_turns(4)
        .build();
    let mut stream = query("用 length 统计「蓝鲸」的字符数。", options).await?;
    while let Some(item) = stream.next().await {
        if let Message::Result(turn) = item? {
            if turn.is_error {
                return Err("结构化查询失败".into());
            }
            let output = turn.structured_output.ok_or("未收到结构化结果")?;
            println!("{}", output["count"].as_u64().ok_or("计数格式错误")?);
        }
    }
    Ok(())
}
```

- 两种 Schema 的根都要声明 `"type": "object"`，支持文档内的 `$ref`，不读取外部文件或 URL。注册时检查工具名、重名和输入 Schema。输出 Schema 在启动前检查，再通过 `--json-schema` 交给 CLI 执行。调用方仍应检查 `is_error` 和 `structured_output`。
- 工具参数不符合 Schema 时不会执行回调。模型可见的业务错误用 `Ok(McpToolResult::error(...))`，回调的 `Err` 会转换为不含内部详情的 JSON-RPC 错误。文本和图片可用 `with_content` 组合。
- `max_budget_usd` 传入正的有限金额。CLI 按估算费用检查预算，单次请求可能超出剩余额度。超过上限时检查 `error_max_budget_usd`，并继续读取进程退出状态。
- `thinking` 还支持 `ThinkingConfig::Enabled { budget_tokens: 2048 }` 和 `Disabled`。推理强度可选 `Low`、`Medium`、`High`、`XHigh` 或 `Max`。具体支持范围由 CLI 和所选模型决定。

## 本地会话记录与分支

`SessionStore` 同步读写本机 JSONL，无需启动 CLI 或请求模型。在异步服务中，批量操作可交给 `tokio::task::spawn_blocking`。`discover()` 按 `CLAUDE_CONFIG_DIR`、用户目录下的 `.claude` 查找配置根目录。若仅给子进程设置了配置目录，请用 `SessionStore::new(config_dir)` 指向同一个目录。

```rust,no_run
use claude_agent_sdk::{ClaudeOptions, ForkSessionOptions, SessionQuery, SessionStore};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let store = SessionStore::discover()?;
    let cwd = std::env::current_dir()?;
    let scope = SessionQuery::default().directory(&cwd);
    let sessions = store.list_sessions(scope.clone().limit(10).offset(0))?;
    let latest = sessions.first().ok_or("没有本地会话")?;
    let messages = store.get_session_messages(&latest.session_id, scope)?;
    let last = messages.last().ok_or("没有可见消息")?;
    let branch = store.fork_session(&latest.session_id, ForkSessionOptions::default()
        .directory(&cwd).up_to_message_id(&last.uuid).title("实验分支"))?;
    let options = ClaudeOptions::builder().cwd(cwd).resume(branch.session_id).build();
    // 将 options 传给 ClaudeClient::connect 或 query。
    Ok(())
}
```

- 列表按最近修改时间倒序排列，`get_session_info(id, Some(&cwd))` 读取单条元数据。历史按当前分支的时间顺序返回，可用 `SessionMessage::text()` 读取文本或通过 `message` 读取完整内容。两种查询都先过滤再分页。
- 分支生成新的会话与消息 UUID，保留父子关系、压缩引用和内容替换记录。历史和分支优先采用当前父链的工具结果，只补齐缺少的并行结果。
- 普通截止消息会包含在分支内。以压缩边界或边界与摘要之间的排队提示为截止点时，分支结束于该次压缩之前。以摘要为截止点时，分支到摘要为止，不再回放该摘要之后的保留消息。
- 也可以在下次启动时使用 `.resume(id).fork_session(true)` 或 `.continue_conversation(true).fork_session(true)`。用 `.session_id(uuid)` 给新会话或新分支指定 UUID。
- 先关闭写入该记录的客户端。`delete_session(id, Some(&cwd))` 永久删除主记录。如需同时清除同名目录中的子代理记录和工具输出，改用 `delete_session_with_subagents`。两者都保留文件备份。跨项目查找遇到重复 UUID 会拒绝操作。使用 `.no_session_persistence(true)` 时不应依赖后续恢复。

本地 `SessionQuery` 默认查找同一 Git 仓库的其他工作树，使用 `include_worktrees(false)` 限定当前目录。修改和删除始终遵守指定目录。历史保留可见的压缩摘要，支持嵌套子代理目录和 `.meta.json` 记录的父代理、工具调用关系。

- `store.archive_session(id, Some(&cwd))?` 与 `unarchive_session` 修改本地归档标记。列表仍包含归档会话。查看 `SessionInfo.archived` 判断状态，新用户提示会解除归档。外部存储不读写该标记。
- 本地列表用 `include_programmatic(false)` 排除 SDK、守护进程和嵌套终端创建的会话。历史用 `include_system_messages(true)` 包含系统消息，两种筛选都在分页前执行。
- 镜像补写后按父链恢复历史。并行工具优先匹配同一助手响应的直接子结果，按时间展示调用。排队提示可用原始 `source_uuid` 读取和截断分支。

用 `session_name("标题")` 设置启动名称。关闭写入进程后，调用 `store.rename_session(id, "新标题", Some(&cwd))?` 或 `store.tag_session(id, Some("待复核"), Some(&cwd))?` 追加元数据。标签传 `None` 即可清除。

启动时用 `resume(id).resume_session_at(message_uuid)` 保留截至指定消息的历史，通常同时设置 `fork_session(true)`。再加 `resume_drops_turn(prompt_uuid)` 可要求 CLI 校验被截断的部分仅属于该用户提示发起的轮次。校验不通过时启动失败。此操作不回滚磁盘文件。

`SessionStore::list_subagents` 列出子代理 ID，`get_subagent_messages(session_id, agent_id, query)` 读取独立历史，沿用 `SessionQuery` 的项目目录和分页选项。

### 外部会话存储

`session_store` 接受 `Arc<dyn ExternalSessionStore>`。实现 `append` 和 `load` 可接入数据库或对象存储。按 `SessionKey` 的项目、会话 UUID 和子路径隔离数据。按顺序追加，按 UUID 去重，保留所有不含 UUID 的元数据。请像保护原始提示词一样保护这些记录。

```rust
use claude_agent_sdk::{ClaudeOptions, InMemorySessionStore};
use std::sync::Arc;

let store = Arc::new(InMemorySessionStore::new());
let base = ClaudeOptions::builder().session_store(store.clone());
let first = base.clone().build();
// 首轮完成后，用 result.session_id 和相同工作目录恢复。
let resume = |id: String| base.resume(id).build();
```

新会话保留本地记录并通过 CLI 的 `--session-mirror` 复制到存储。默认采用 `SessionMirrorMode::BestEffort` 和 `SessionMirrorFlushMode::Batched`。SDK 在超过批量阈值、收到结果、空闲或 EOF 时刷新，在交付结果前等待已收到的批次完成。读写时限默认沿用 `request_timeout`，可分别设置 `session_store_load_timeout` 和 `session_store_write_timeout`。外部存储与关闭持久化、文件检查点互斥。

尽力写入按 `SessionKey` 合并和独立重试。非超时失败默认共尝试三次，间隔 200 和 800 毫秒，超时不重试。无 UUID 的元数据也参与重试，适配器应原子追加以免部分写入后重复。最终失败会产生 `mirror_error` 并继续交付结果，失败批次可能丢失。可注册 `on_session_mirror_error` 监控。需要沿用旧行为时，同时选择 `session_mirror_mode(SessionMirrorMode::Strict)` 和 `session_mirror_flush_mode(SessionMirrorFlushMode::Eager)`，立即启动写入，首次失败即终止会话。

按 UUID 恢复时，缺失记录会报错。`continue_conversation(true)` 需要实现 `list_sessions`，按修改时间从新到旧跳过无效 UUID、空记录、缺失记录和旁支。找不到可恢复的会话时新建，后端报错则终止。实现 `list_subkeys` 可恢复子代理记录。恢复使用独立临时配置目录，退出后清理，不复制用户凭据和设置，请通过子进程环境提供必要配置。`InMemorySessionStore` 仅适用于测试和进程内使用。详见[外部存储协议](https://code.claude.com/docs/en/agent-sdk/session-storage)。

`ExternalSessionManager::new(store.clone())` 在同一个适配器上提供异步列表、详情、消息分页、重命名、标签、分支、子代理和删除接口。列表按需读取历史。适配器可以用 `fold_session_summary` 增量维护摘要并实现 `list_session_summaries`，减少分页时加载的完整记录。跨项目查找需要实现 `list_projects`，同一 UUID 匹配多个项目时需指定目录。删除主记录会一并删除子记录。`with_timeout` 可限制每次存储调用。

与 Python SDK 共享摘要时，列表依次尝试自定义标题、AI 标题、最后提示、摘要提示和首条提示，兼容旧版 Rust 的 `auto_title`。无法提取标题的主会话按分页需要回读正文。

严格模式合并多个键时调用 `append_batch(&[SessionAppendBatch])`。适配器默认逐批调用 `append`，中途失败时前几批可能已生效。需要事务时请覆盖 `append_batch`。

### 导入历史与补写镜像

先停止写入，再用 `import_session_to_store` 把本地 JSONL 按文件顺序追加到外部存储。适用于迁移已有会话或补写 `mirror_error` 涉及的记录。配置目录由调用方指定时，改用 `SessionStore::new(config_dir).import_session_to_store(...)`。

```rust,no_run
use claude_agent_sdk::{ExternalSessionStore, ImportSessionOptions, import_session_to_store};

async fn backfill(id: &str, store: &dyn ExternalSessionStore) -> claude_agent_sdk::Result<()> {
    let options = ImportSessionOptions::default().directory(std::env::current_dir()?);
    let report = import_session_to_store(id, store, options).await?;
    println!("已提交 {} 条记录，共 {} 批，含 {} 个子代理",
        report.entries, report.batches, report.subagents);
    if !report.skipped_sidecars.is_empty() {
        eprintln!("有 {} 份子代理元数据未能解析", report.skipped_sidecars.len());
    }
    Ok(())
}
```

默认每批最多 500 条或约 1 MiB，单条超限时独立追加。可用 `batch_size(n)` 调整条数，`timeout(duration)` 限制每次追加。默认包含嵌套子代理和元数据，`include_subagents(false)` 仅导入主记录。可选元数据格式损坏时检查 `skipped_sidecars`。读取或追加失败会停止导入，已写入的批次保留。重复导入依赖适配器按 UUID 去重，没有 UUID 的标题、标签等可能再次追加。

## 文件检查点

启动时调用 `.enable_file_checkpointing(true)`，SDK 会为 CLI 开启检查点并请求回放用户消息。从 `Message::User` 取 `checkpoint_id()`，保存要回退到的那条提示词的 UUID。工具结果和子代理消息不会被当作检查点。读完本轮后，用保持连接的客户端预览并按需执行恢复。

```rust,no_run
use claude_agent_sdk::ClaudeClient;

async fn restore(client: &ClaudeClient, checkpoint: &str, confirmed: bool)
    -> Result<(), Box<dyn std::error::Error>>
{
    let preview = client.preview_rewind_files(checkpoint).await?;
    if !preview.can_rewind {
        return Err("此检查点不可恢复".into());
    } else if confirmed {
        client.rewind_files(checkpoint).await?;
    } else {
        println!("预计新增 {:?} 行，删除 {:?} 行", preview.insertions, preview.deletions);
    }
    Ok(())
}
```

关闭进程后仍需回滚时，保存 `result.session_id` 和检查点 UUID。用原工作目录、配置目录和 `.resume(session_id).enable_file_checkpointing(true)` 重新连接，即可用原检查点预览和恢复。

恢复会覆盖被跟踪文件的后续修改，保留对话历史。仅依赖 CLI 支持的编辑工具所记录的变更，Shell 命令和外部写入不保证可恢复。详见[文件检查点说明](https://code.claude.com/docs/en/agent-sdk/file-checkpointing)。

## 运行时控制

以下方法可在读取消息期间通过 `ClaudeClient` 的克隆调用。初始化信息的四个查询是同步方法，不产生额外的 CLI 请求。列表缺失或格式错误会返回 `Error::Protocol`。

| 方法 | 用途 |
| --- | --- |
| `supported_models()` | 返回 `Vec<ModelInfo>`，含模型标识、显示名、推理强度和能力信息。 |
| `supported_commands()` | 返回 `Vec<SlashCommand>`，含命令名、说明和参数提示。 |
| `supported_agents()` | 返回 `Vec<AgentInfo>`，含代理名、说明和可选模型。 |
| `account_info()` | 返回 `Option<AccountInfo>`，CLI 未披露时为 `None`。请保护邮箱和组织信息。 |
| `get_mcp_status()` | 查询服务名、连接状态、错误和扩展字段。 |
| `set_mcp_permission_mode_override(name, mode)` | 为单个服务设置更严格的 `McpPermissionMode::Default` 或 `Auto`，传 `None` 清除。服务尚未连接时注意返回的警告。 |
| `get_settings()`、`apply_flag_settings(settings)` | 读取生效配置和来源，或传入 JSON 对象更新进程内设置。 |
| `update_settings(source, settings)` | 持久写入设置。项目本地 `LocalSettings` 只接受字符串 `outputStyle`，用户 `UserSettings` 只接受字符串 `effortLevel`。 |
| `reload_plugins()`、`reload_skills()`、`reload_output_styles()` | 重新发现插件、技能和输出样式。 |
| `read_file(path)`、`seed_read_state(path, mtime)` | 按 CLI 权限读取文件，或以毫秒修改时间登记已读状态。 |
| `read_mcp_resource(server, uri)` | 读取 MCP 的 `ui://` 资源，返回的内容应按不可信数据处理。 |
| `list_background_tasks()` | 同步读取最近的 `background_tasks_changed` 快照，前台任务启动不会改变该列表。 |
| `background_tasks(tool_use_id)` | 将指定工具调用移到后台，传 `None` 处理所有符合条件的前台任务。 |
| `set_mcp_servers(servers)` | 用 `BTreeMap<String, McpServerConfig>` 替换动态服务集合，检查返回的 `added`、`removed` 和逐项 `errors`。 |
| `toggle_mcp_server(name, enabled)`、`reconnect_mcp_server(name)` | 启停或重连服务。实测 CLI `2.1.358` 支持 stdio 重连，直接重连进程内 SDK 服务会被拒绝，可先禁用再启用。 |
| `stop_task(id)` | 传入 `SystemMessage::task_id()` 返回的后台任务 ID。请求确认后，继续读取任务状态通知。 |
| `get_context_usage()` | 获取上下文用量。用 `get_context_usage_with_detail` 选择 `Summary` 或 `Full`。 |
| `get_context_usage_typed(detail)` | 返回 `ContextUsage`，可读取各分类、工具、消息和 API 的用量。传 `None` 沿用 CLI 默认详细程度。 |
| `set_max_thinking_tokens(limit)` | 在支持的模型上更新后续轮次的推理预算，`Some(0)` 关闭推理，`None` 恢复启动配置。 |
| `set_thinking_display(display)` | 单独切换显示模式，传 `None` 清除覆盖。短标题 `Highlights` 受模型和服务端限制。 |
| `set_max_thinking_tokens_with_display(limit, display)` | 同时设置预算和显示。CLI 拒绝显示模式时，预算仍可能已生效。 |

动态配置支持 `Stdio`、`Http`、`Sse` 和 `Sdk(server)`。保留已有进程内服务时，按原名称传入 `ExistingSdk`。替换同名回调前请先移除旧服务。只加载可信配置，避免记录服务参数、请求头和状态中的私有数据。

## 启动与错误处理

| 配置 | 语义 |
| --- | --- |
| `cli_path` | 手动指定可执行文件。默认搜索 PATH 和本机常见安装目录，Windows 识别 `.exe` 和 `.cmd`，Unix 检查执行权限。 |
| `verbatim_prompts(true)` | 在用户帧上设置 `client_composed`，要求 CLI 保留斜杠命令和 @文件引用的原文。 |
| `extra_args` | 传入可信的 `--flag` 或 `--flag=value` 列表，每项作为独立参数。协议和恢复等保留选项会被拒绝。 |
| `max_message_bytes` | 限制每条输入和输出 NDJSON 的字节数，不含换行符，超过限制返回 `MessageTooLarge`。默认不限。 |
| `custom_transport` | `CustomTransport::new` 接受非阻塞工厂，每次连接传入启动参数并返回 Tokio 的读写端。参数可能含私有配置。由调用者管理进程、环境和目录，不能同时设置子进程选项或会话镜像。进程 ID 为 0。 |
| `cwd`、`env`、`env_remove`、`env_clear` | 只改变子进程。默认继承环境，显式 PATH 覆盖搜索路径。清空环境后可按需加入系统变量。 |
| `client_app` | 设置 CLI 请求中的公开应用标识，优先于环境变量 `CLAUDE_AGENT_SDK_CLIENT_APP`。用 `.client_app("")` 关闭。 |
| `request_timeout` | 默认 60 秒，覆盖控制请求的写入和应答，以及用户消息写入。超时后移除请求映射，迟到的响应不会串到新请求。SDK 不自动重试。 |
| `initialize_timeout` | 默认沿用请求超时，可为需要较长启动时间的 MCP 服务单独设置。 |
| `idle_timeout` | 默认关闭。设置后限制 `query` 或 `receive_response` 等待下一条消息的时间。会话读超时后可以继续接收、请求中断或关闭。 |
| `shutdown_timeout` | 默认 5 秒。先结束 stdin，超时后强制终止并返回错误。另有同样时长的管道排空上限。 |
| `message_buffer_capacity` | 默认 4096 条应用消息。默认满队列会报告 `BufferFull` 并结束连接。单条消息占用随长度增长。 |
| `message_backpressure` | 可选。队列满后按每条消息的时限等待空位，超时返回 `Timeout`。等待期间可处理紧随其后的控制帧，遇到下一条应用消息时暂停读管道，请保持消费者运行。 |
| `callback_timeout` | 默认无本地上限。限制审批、Hook 和进程内 MCP 异步回调。逐个 Hook 设置的时限优先。 |
| `stderr` | 独立任务按行交给同步回调。回调应快速返回。默认持续排空且不打印。 |

本地子进程默认使用 `CLAUDE_CODE_ENTRYPOINT=sdk-cli`，便于 `include_programmatic(false)` 排除 SDK 会话。可用 `env` 覆盖或 `env_remove` 移除。即使调用 `env_clear()`，SDK 仍会设置默认入口，并始终将 `CLAUDE_AGENT_SDK_VERSION` 设为当前 Rust SDK 的版本。

应用标识可用 `my-app/1.0` 或 `@org/my-app` 等格式，最长 128 个 ASCII 字符。包名和可选版本以字母或数字开头，可含 `.`、`_`、`-`，版本还可含 `!` 和 `+`。非法值在启动前返回 `Error::InvalidOption`。本项目使用外部 CLI，默认不推导应用名，也不转发外层会话的 `CLAUDE_AGENT_SDK_DERIVED_CLIENT_APP`。要公开调用方的 Cargo 包名和版本，可使用以下写法，宏会去掉版本中的 `+构建元数据`。

```rust
use claude_agent_sdk::{ClaudeOptions, ToolsPreset, cargo_client_app};

let options = ClaudeOptions::builder()
    .client_app(cargo_client_app!())
    .tools(ToolsPreset::ClaudeCode)
    .build();
```

Windows 下优先使用原生 `claude.exe`。识别到标准 npm 或 pnpm 的 Claude 启动器时，直接运行其原生文件或通过 Node 运行对应脚本。普通 `.cmd`、`.bat` 拒绝引号、换行及危险展开字符。命令行过长时系统提示词、追加提示词、MCP 和设置可转存临时文件，进程退出后清理。仍超限会明确报错。用户提示词始终通过 stdin 发送。

`Error` 区分找不到 CLI、启动失败、进程异常退出、JSON 和协议错误、拒绝控制请求及超时。CLI 正常返回的失败轮次仍是 `Message::Result`，应检查 `is_error`。超时不保证已经写出的操作尚未执行。

默认错误格式不会回显帧、stderr 或远端错误正文。显式访问 `ControlError::message()`、`initialize_response()`、stderr 及原始消息时，请保护其中的账户、路径和输入内容。不要将凭据放在 CLI 参数、提示词或回调响应中。

## 协议与模块

- `src/transport.rs` 使用 `tokio::process` 和三个独立管道任务。基础参数为 `--print --input-format stream-json --output-format stream-json --verbose`，注册审批回调时追加 `--permission-prompt-tool stdio`。本机 CLI 的帮助未单列该参数，已用真实握手验证。
- `src/control.rs` 和 `src/runtime.rs` 负责控制请求，使用 `request_id` 关联乱序返回。反向请求并发调度，支持 `control_cancel_request`。
- `Message` 可直接匹配 `RateLimitEvent`、`ConversationReset`、`ToolProgress` 等事件。对 `Message::System` 调用 `typed()` 可得到 `SystemEvent`，包括任务启动、进度、更新、完成和会话状态变化。未知消息或块保留为 `Unknown(Value)`，扩展字段保存在 `extra` 中。已知帧缺失必需字段会报错。
- `ResultMessage` 的 `origin` 标明触发来源，`stop_reason` 和 `terminal_reason` 分别描述模型与代理循环的结束原因。`typed_usage()?` 读取本轮用量，`typed_model_usage()?` 读取分模型累计值，跨轮统计取最新值。`ContentBlock::ServerToolUse` 和 `ServerToolResult` 表示服务端执行的工具，宿主无需回传结果。
- `src/mcp.rs` 实现[工具服务](https://modelcontextprotocol.io/specification/2025-11-25/server/tools)与分发。`src/sessions.rs` 和 `src/sessions/transcript.rs` 负责本地会话定位及历史重建。
- `src/client.rs`、`src/options.rs` 和 `src/error.rs` 提供公开 API、配置和错误类型。

字段以 [Claude Code CLI 参考](https://code.claude.com/docs/en/cli-reference)、[Python SDK 控制协议实现](https://github.com/anthropics/claude-agent-sdk-python/blob/main/src/claude_agent_sdk/_internal/query.py)、[TypeScript SDK 权限说明](https://code.claude.com/docs/en/agent-sdk/typescript)、[流式输出](https://code.claude.com/docs/en/agent-sdk/streaming-output) 和 [Hooks 参考](https://code.claude.com/docs/en/hooks) 为依据。控制帧属于 CLI 与 SDK 间的实现协议，升级后建议重跑本机联调。

## 版本与发布

Rust SDK 采用 [MIT 许可证](./LICENSE)，发布包不含 Claude Code CLI。最低 Rust 版本为 1.95。版本号以 `Cargo.toml` 为准，同步更新锁文件和 `CHANGELOG.md`。在干净工作区执行以下命令只做发布预演。

```sh
cargo publish --locked --dry-run --registry crates-io -p claude-agent-sdk-stdio
```

GitHub Actions 在 Linux、Windows 和 macOS 检查格式、Clippy、测试和文档，并在最低 Rust 版本上验证打包。正式发布需要在 GitHub 的 `crates-io` 环境配置受保护的发布凭据 `CRATES_IO_TOKEN`，选择对应的 `v版本号` 标签手动运行 Publish to crates.io，输入不带 v 的版本号。工作流核对版本、标签与变更记录，执行预演后上传。普通提交和标签推送只运行 CI。

## 验证与运行

在项目根目录执行以下命令。工作区内的 `tests/offline` 是独立的 Rust Mock CLI 包，与库分开构建。默认测试只启动 Mock，不请求模型。首次下载依赖后可使用 `cargo test --offline`。

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo fmt --all --check
```

安装原生 CLI 后，可在隔离的临时目录运行无需账号的联调。测试用回环地址上的 Rust 服务模拟 [Messages 流](https://platform.claude.com/docs/en/build-with-claude/streaming)，由真实 CLI 调用工具、恢复会话、回滚文件并触发预算限制。后台任务测试需要 Bash，会启动并停止短暂的 `sleep` 进程。工作区还会启动本地 stdio 测试服务核对重连。

```sh
cargo test --workspace --locked -- --ignored --skip live_query
```

以下命令会使用已配置的模型服务，可能产生费用。`live_query` 默认使用 CLI 的模型，可通过环境变量 `CLAUDE_SDK_TEST_MODEL` 指定可用模型。它禁用工具和会话持久化，限制为一轮并设置 0.25 美元估算预算，检查流式增量、助手消息、最终结果及输出用量。

```sh
cargo test --test real_cli live_query -- --ignored --exact --nocapture
cargo run --example query -- "介绍一下 Rust 的 Stream"
cargo run --example multi_turn
cargo run --example permissions
```
