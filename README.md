# Claude Agent SDK for Rust（非官方）

通过 Tokio 启动本机 `claude` 子进程，在 stdin 和 stdout 之间双向传输 NDJSON。SDK 使用原生 Rust，禁止 unsafe 代码，无需 Python、Node.js 桥接或自定义 FFI。使用原生 Claude Code 安装包时，运行程序只需本地 CLI 和 Rust 构建产物。

本项目独立维护，与 Anthropic 无隶属关系。协议核对环境为 Windows、Claude Code `2.1.358`、Rust `1.95.0`。离线测试不需要安装 Claude 或配置账号。

## 接入

在相邻的 Rust 项目中添加本地依赖，按实际目录调整 `path`。Cargo 包名是 `claude-agent-sdk-rs`，代码中导入 `claude_agent_sdk`。

```toml
[dependencies]
claude-agent-sdk = { package = "claude-agent-sdk-rs", path = "../claude agent sdk rs" }
futures-util = "0.3"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

真实查询沿用 CLI 的认证和计费配置。先在可信目录确认 `claude --version` 可用。CLI 的非交互模式会跳过工作区信任对话框，请为不可信输入限制工具、工作目录和环境变量。

## 单次查询

`query` 启动独立进程并返回可直接调用 `.next().await` 的流。它在本轮 `result` 到达时开始关闭 stdin。请把流读完，以便发现结果之后的退出错误。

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
- `receive_response()` 包含下一条 `result` 并在此结束。提前结束且无结果会返回 `Error::MissingResult`。
- `receive_messages()` 跨轮读取，直到连接结束。`next_message().await` 每次只读一个消息。
- `interrupt()` 等待 CLI 确认中断。本轮剩余消息仍在队列中。若只中止读取，CLI 仍可能继续生成。
- `close().await` 可重复调用。丢弃最后一个客户端或未读完的单次查询流会触发子进程回收。

## 权限、Hook 和 MCP

`can_use_tool` 接收 CLI 转交的审批请求。已被权限规则或模式自动批准的调用可能不会触发审批。需要在工具运行前检查时，注册 `PreToolUse`，并用 `HookOutput::ask` 显式要求审批，或用 `HookOutput::deny` 拦截。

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
- `hook(event, matcher, callback)` 可以多次注册。CLI 负责匹配。回调返回 `HookOutput`，支持阻断、补充上下文及修改输入。CLI 取消反向请求时，SDK 丢弃对应 future，已发生的外部副作用无法回滚。
- `mcp_server(name, callback)` 为进程内 SDK MCP 服务路由原始 JSON-RPC 消息。回调返回 `Ok(Some(reply))`，通知可以返回 `Ok(None)`。服务负责实现初始化、工具发现和执行等 MCP 方法。

## 启动与错误处理

| 配置 | 语义 |
| --- | --- |
| `cli_path` | 手动指定可执行文件。默认搜索 PATH 和本机常见安装目录，Windows 识别 `.exe` 和 `.cmd`，Unix 检查执行权限。 |
| `cwd`、`env`、`env_remove`、`env_clear` | 只改变子进程。默认继承环境，显式 PATH 覆盖搜索路径。清空环境后可按需加入系统变量。 |
| `request_timeout` | 默认 60 秒，覆盖控制请求的写入和应答，以及用户消息写入。超时后移除请求映射，迟到的响应不会串到新请求。SDK 不自动重试。 |
| `initialize_timeout` | 默认沿用请求超时，可为需要较长启动时间的 MCP 服务单独设置。 |
| `idle_timeout` | 默认关闭。设置后限制 `query` 或 `receive_response` 等待下一条消息的时间。会话读超时后可以继续接收、请求中断或关闭。 |
| `shutdown_timeout` | 默认 5 秒。先结束 stdin，超时后强制终止并返回错误。另有同样时长的管道排空上限。 |
| `message_buffer_capacity` | 默认 4096 条应用消息。超限会报告 `BufferFull` 并结束连接，避免阻塞控制消息。单条 NDJSON 使用动态缓冲区，内存消耗随消息长度增长。 |
| `stderr` | 独立任务按行交给同步回调。回调应快速返回。默认持续排空且不打印。 |

Windows 批处理启动器会再次解释参数，SDK 拒绝含引号、换行或危险展开字符的批处理参数。涉及复杂系统提示词或 JSON 配置时请用 `cli_path` 指向原生 `claude.exe`。用户提示词始终通过 stdin 发送。

`Error` 区分找不到 CLI、启动失败、进程异常退出、JSON 和协议错误、拒绝控制请求及超时。CLI 正常返回的失败轮次仍是 `Message::Result`，应检查 `is_error`。超时不保证已经写出的操作尚未执行。

默认错误格式不会回显帧、stderr 或远端错误正文。显式访问 `ControlError::message()`、`initialize_response()`、stderr 及原始消息时，请保护其中的账户、路径和输入内容。不要将凭据放在 CLI 参数、提示词或回调响应中。

## 协议与模块

- `src/transport.rs` 使用 `tokio::process` 和三个独立管道任务。基础参数为 `--print --input-format stream-json --output-format stream-json --verbose`，注册审批回调时追加 `--permission-prompt-tool stdio`。本机 CLI 的帮助未单列该参数，已用真实握手验证。
- `src/control.rs` 发送 `initialize`、`interrupt`、`set_model` 和 `set_permission_mode`，使用 `request_id` 关联乱序返回。反向请求并发调度，支持 `control_cancel_request`。
- `src/message.rs` 和 `src/callbacks.rs` 定义消息、内容块和回调类型。未知消息或块保留为 `Unknown(Value)`，扩展字段保存在 `extra` 中。已知帧缺失必需字段会报错。
- `src/client.rs`、`src/options.rs` 和 `src/error.rs` 提供公开 API、配置和错误类型。

字段以 [Claude Code CLI 参考](https://code.claude.com/docs/en/cli-reference)、[Python SDK 控制协议实现](https://github.com/anthropics/claude-agent-sdk-python/blob/main/src/claude_agent_sdk/_internal/query.py)、[TypeScript SDK 权限说明](https://code.claude.com/docs/en/agent-sdk/typescript)、[流式输出](https://code.claude.com/docs/en/agent-sdk/streaming-output) 和 [Hooks 参考](https://code.claude.com/docs/en/hooks) 为依据。控制帧属于 CLI 与 SDK 间的实现协议，升级后建议重跑本机联调。

## 验证与运行

在项目根目录执行以下命令。工作区内的 `tests/offline` 是独立的 Rust Mock CLI 包，与库分开构建。默认测试只启动 Mock，不请求模型。首次下载依赖后可使用 `cargo test --offline`。

```sh
cargo test
cargo clippy --all-targets
cargo fmt --check
```

已安装本机 CLI 时，可以只运行两个无需真实账号的联调测试。第一个检查握手和动态控制，第二个用本机回环地址上的 Rust 服务模拟 [Messages 流](https://platform.claude.com/docs/en/build-with-claude/streaming)，由真实 CLI 执行临时目录中的工具调用。

```sh
cargo test --test real_cli -- --ignored --skip live_query
```

以下命令会使用已配置的模型服务，可能产生费用。

```sh
cargo test --test real_cli live_query -- --ignored --exact
cargo run --example query -- "介绍一下 Rust 的 Stream"
cargo run --example multi_turn
cargo run --example permissions
```
