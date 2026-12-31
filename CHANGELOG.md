# 变更记录

版本号遵循 [SemVer](https://semver.org/lang/zh-CN/)。发布前在本文件整理变更，并保持 Cargo.toml 的版本和 Git 标签一致。

## 未发布

## [0.1.0]

首个版本使用 Cargo 包名 `claude-agent-sdk-stdio`，Rust 导入名为 `claude_agent_sdk`。

- 提供基于本地 Claude Code CLI 的异步单次查询、多轮会话、流式消息、运行时控制、文件检查点和进程内 MCP 工具。
- 支持强类型 Hook 事件、逐项超时、工具审批、消息队列背压和 Windows 启动器参数处理。
- 支持自定义代理、限并发多代理任务、Skills、插件、沙箱、备用模型、任务 Token 预算和 Beta 请求头。
- 提供本地会话历史、重命名、标签、分支和删除操作，可将主会话与子代理记录镜像到外部存储并恢复。
