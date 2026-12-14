# codex-relay 单容器设计与验收方案

版本 1.3 · 2026-12-14 · 实现基线 `feat/codex-relay@2be0aef92c` · 服务器 Fork CLI 与模拟上游联调通过，项目 API 推理待验收

## 1. 交付目标与现状

单个 Rust 容器通过 HTTP SSE 提供 `POST /v1/responses`。客户端负责读取工作区、审批、执行工具和回传结果。当前验收使用服务器上由本 Fork 的 `479da04f3d` 编译的 `~/codex-build/bin/codex`（`codex-cli 0.0.0`），Relay 在独立的非 root 容器中运行。两者只通过 HTTP 通信。多账户调度、`codex-router` 和 WebSocket 留待后续评估。

| 能力 | 服务器实测 | 范围 |
|---|---|---|
| CLI 与工具 | 2 轮、7 个请求、5 次工具结果，`sample.txt` 从 `value=1` 改到 `2` 再改到 `3`，核对 `git diff` | 模拟上游返回预设的工具调用，Fork CLI 实际执行。因服务器限制嵌套用户命名空间，测试通过独立只读容器隔离 CLI |
| SSE 与会话 | 首事件屏障、断开取消、延迟 EOF、相同会话两轮、过期、迟到请求、并行工具历史 | 只使用公开 API 的完整历史和内部缓存键。可选状态头只记录存在性并从下游响应过滤 |
| 认证与错误 | 32 个独立会话并发收到 401，重载一次，32 次重试。另测 429、持续 401 和恢复探针 | 测试使用临时合成密钥。真实上游推理、实际缓存用量和长时间负载仍待验证 |
| 回归 | `codex-api` 客户端 13 项、Relay 单测 4 项、Clippy、格式检查通过 | 复现步骤见第 8、9 节 |

GitHub Actions 运行 `49231378401` 已通过。服务器拉取对应的 GHCR 镜像后复测两轮工具调用，摘要和复现命令见第 8 节。

容器使用专用项目 API 密钥文件。调用方持有独立的 Relay 访问凭证。每个进程配置一个调用方和一个上游项目。原生 CLI 的个人登录文件由 CLI 自行管理。

## 2. 源码复用与调用边界

以分叉点 `9b2441946e` 为原生基线。运行 `git diff --stat 9b2441946e..42e7c8e` 可复核 Fork 的代码改动。其后的 `673136428b` 和 `3f810d4244` 只修改了本设计文档。开发前先检查下表的现有入口、调用方和测试。共享库改动单独提交，并补调用方回归测试。

### 2.1 Codex 原生能力

| 能力 | 源码入口 | 由谁负责 |
|---|---|---|
| 登录与 OAuth 恢复 | [浏览器登录](../codex-rs/cli/src/login.rs#L298)、[设备码登录](../codex-rs/cli/src/login.rs#L443)、[状态查询](../codex-rs/cli/src/login.rs#L567)、[AuthManager](../codex-rs/login/src/auth/manager.rs#L2289) | 原生 CLI 管理登录、持久化、刷新互斥与[条件刷新](../codex-rs/login/src/auth/manager.rs#L3577)。Relay 的项目密钥轮换见第 6 节 |
| 请求与工具循环 | [请求构造](../codex-rs/core/src/client.rs#L1362)、[ToolRouter](../codex-rs/core/src/tools/router.rs#L296)、[ToolOrchestrator](../codex-rs/core/src/tools/orchestrator.rs#L112) | Fork CLI 组装指令和历史，按本地策略审批、执行命令、修改文件并回传工具结果 |
| 线程、轮次与缓存 | [会话对象](../codex-rs/core/src/client.rs#L882)、[轮次元数据](../codex-rs/core/src/responses_metadata.rs#L457)、[缓存用量解析](../codex-rs/codex-api/src/sse/responses.rs#L136) | CLI 维护当前轮次、历史和缓存键，解析 `cached_tokens`。M0 验证目标版本实际发送的标识 |
| 客户端配置与请求头 | [Provider 配置](../codex-rs/model-provider-info/src/lib.rs)、[build_session_headers](../codex-rs/codex-api/src/requests/headers.rs#L27) | CLI 支持自定义 Provider。原生助手构造 `session-id` 和 `thread-id`，Relay 按上游契约选择允许的头 |
| 上游 HTTP 传输 | [ResponsesClient](../codex-rs/codex-api/src/endpoint/responses.rs#L48)、[EndpointSession](../codex-rs/codex-api/src/endpoint/session.rs#L125)、[ReqwestTransport](../codex-rs/http-client/src/transport.rs#L58) | Relay 通过公开客户端复用请求编码、认证、连接池和重试策略。`EndpointSession` 属于库内部调用链 |
| 认证接口 | [AuthProvider](../codex-rs/codex-api/src/auth.rs#L34)、[BearerAuthProvider](../codex-rs/model-provider/src/lib.rs#L39)、[Provider](../codex-rs/codex-client/src/provider.rs) | Relay 的 `Snapshot` 实现原生 `AuthProvider`，把版本和请求凭证绑定，避免引入整个 `codex-model-provider` 及其 [codex-login 依赖](../codex-rs/model-provider/Cargo.toml#L25) |

### 2.2 Fork 初始改动（截至 `42e7c8e`）

| 已合入的改动 | 已覆盖的范围 | 还需验证 |
|---|---|---|
| `b58f511a5f` 注册 [codex-relay](../codex-rs/codex-relay/Cargo.toml) | Workspace、锁文件和[初始入口](../codex-rs/codex-relay/src/main.rs) | 服务启动、路由和退出流程。独立设备登录入口已在 `42e7c8e` 回退 |
| `b58f511a5f` 新增[独立工作流](../.github/workflows/codex-relay.yml)、[镜像定义](../Dockerfile.relay.ci) 和[构建忽略规则](../.dockerignore) | 空壳编译、缓存和 GHCR 发布 | 第 9 节的共享库回归、最终镜像冒烟和发布条件 |
| `479da04f3d` 新增 [stream_raw](../codex-rs/codex-api/src/endpoint/responses.rs#L184) 和[回归测试](../codex-rs/codex-api/tests/clients.rs#L598) | 把原生 [StreamResponse](../codex-rs/http-client/src/transport.rs#L31) 在 SSE 解码前返回给调用方，模拟重试后验证原始字节 | 下游首块时序、真实 API、断连取消和多轮工具续传 |

### 2.3 需要适配的原生实现

| 原生实现 | 复用边界 | Relay 要补的部分 |
|---|---|---|
| [responses-api-proxy](../codex-rs/responses-api-proxy/src/lib.rs#L234) | 已有精确路由和流式响应，使用 `tiny_http` 和 `reqwest::blocking`。它完整读取请求体，转发大部分请求头 | 对照其路由与长连接行为，用 Axum 实现有大小限制的入站读取、双向头白名单和取消处理 |
| [ResponsesApiRequest](../codex-rs/codex-api/src/common.rs#L409) 与 [ResponseItem](../codex-rs/protocol/src/models.rs#L1145) | 前者只派生 `Serialize`，后者支持 `Deserialize` | `RelayRequest` 解析外层字段。内部项通过 JSON 标签逐类校验并保留字段，规则见第 5.1 节 |
| [原生事件流](../codex-rs/codex-api/src/sse/responses.rs#L41) 与 [sse_stream](../codex-rs/codex-client/src/sse.rs#L12) | 原生路径消费字节，输出类型化事件或 `data:` 文本。`stream_raw` 在该步骤之前返回 | 保留原始字节，旁路观察终止事件。自行处理首块、超时、取消和租约释放，见第 4 节 |
| [模拟服务](../codex-rs/core/tests/common/responses.rs#L1271)、[连续 SSE 样本](../codex-rs/core/tests/common/responses.rs#L1643) 和[模拟传输](../codex-rs/codex-api/tests/clients.rs#L87) | `core_test_support` [直接依赖 codex-core](../codex-rs/core/tests/common/Cargo.toml#L24)，`RecordingTransport` 位于独立测试文件内 | 优先复用合成事件格式与断言。Relay 的轻量测试补充分块屏障、延迟 EOF、取消和故障计数 |

### 2.4 Relay 实现模块

以下文件位于 `codex-rs/codex-relay/src/`，入口为 [main.rs](../codex-rs/codex-relay/src/main.rs)。阶段编号对应第 9 节的验收计划。

| 文件 | 当前职责 | 阶段 |
|---|---|---|
| `main.rs`、`config.rs` | 启动 Axum，校验配置，初始化共享客户端与并发许可，提供 `/healthz`、`/readyz` 和停机排空 | M1、M6 |
| `handler.rs`、`error.rs` | 下游认证、体积限制、路由、请求编排、错误映射、健康标记和匿名指标 | M1、M4 |
| `upstream.rs` | 配置固定 Provider，复用 `ResponsesClient::stream_raw`，约束上游发送次数 | M1、M4 |
| `stream.rs` | 预读并回放首块，按背压转发，区分终止事件与 EOF，释放传输许可及会话租约 | M1、M3 |
| `extractor.rs` | 字段和模型白名单、指令兼容、工具历史校验、敏感词与路径策略 | M2 |
| `session.rs` | 按调用方和线程关联独立 HTTP 请求，管理轮次、重试、过期、冲突与迟到响应 | M3 |
| `auth_bridge.rs` | 接入项目 API 认证，管理密钥快照、轮换、并发重载、失败冷却和恢复探测 | M1、M4 |

M0 和 M5 使用同一个测试脚本，分别让服务器上的 Fork CLI 直连模拟上游和经由 Relay 访问模拟上游。M6 通过独立工作流验证最终镜像。

### 2.5 目标调用链

```mermaid
sequenceDiagram
    participant W as Fork Codex CLI
    participant H as Relay handler
    participant S as SessionStore
    participant C as ResponsesClient
    participant U as Responses API
    W->>H: POST /v1/responses
    H->>H: 认证、限流、字段校验、脱敏
    H->>S: 建立或续接本轮，取得租约
    H->>C: stream_raw，传入已编码请求
    C->>U: POST /responses
    U-->>C: 状态、响应头、字节流
    C-->>H: StreamResponse 或 ApiError
    H->>H: 校验响应头并预读首个非空块
    alt 提交前超时
        H->>S: 撤销暂存状态并归还租约
        H-->>W: HTTP 504 JSON
    else 开始传输
        H->>S: 核对租约并提交本轮状态
        opt 终止事件之前有数据块
            H-->>W: HTTP 200 与首块、后续原始字节
        end
        H->>S: 识别完整终止事件，释放本次请求的租约
        H-->>W: 交付包含终止事件末尾的原始块，若为首块则同时返回 200
        opt 存在本地工具调用
            W->>W: 本地批准并执行工具
            W->>H: 携带工具结果的下一次请求
        end
    end
```

`Provider` 的基地址由部署配置固定，默认 `https://api.openai.com/v1`。现有客户端追加 `/responses`。启动测试断言请求路径恰为 `/v1/responses`。拒绝下游指定上游地址、账户、转发代理或鉴权头。跨域重定向按错误处理。

## 3. M0 项目 CLI 协议采样与 HTTP 契约

### 3.1 采样与放行条件

1. 记录服务器 Fork CLI 的提交与版本。在临时 Git 仓库中使用第 8 节的独立 Provider 配置，将地址指向本机模拟服务。使用合成输入、虚构路径和测试凭证。
2. 模拟服务依次返回工具调用和完成事件。让 CLI 回传工具结果，再发送一次相同文本的新提问。另测并行工具、独立线程、历史恢复和压缩。记录方法、路径、编码、字段类型、消息顺序以及各标识是否相等。只保存脱敏后的合成样本。
3. 对照 [HTTP 请求选项](../codex-rs/core/src/client.rs#L1865)、[会话头](../codex-rs/codex-api/src/requests/headers.rs#L27) 和 [轮次元数据](../codex-rs/core/src/responses_metadata.rs#L457)。检查 `thread-id` 的跨轮稳定性、`turn_id` 的可用性以及工具输出的 `call_id`。在样本里标出缺失字段。
4. 用样本确定支持的 CLI 版本、路径和输入格式。若必需请求使用额外端点、压缩编码或增量历史，先补齐对应契约与测试，再宣布该版本兼容。M0 的输出是可重放的请求样本及预期状态转换表。

### 3.2 路由与请求头

| 路由 | 成功响应 | 约束 |
|---|---|---|
| `GET /healthz` | `200 {"status":"ok"}` | 只判定进程存活 |
| `GET /readyz` | `200` 或 `503` | 检查本地配置、密钥可读性、停机状态和已知失效状态。探针不消耗推理额度 |
| `POST /v1/responses` | `200 text/event-stream` | 仅接收经过认证的 JSON 请求。其他方法返回 405，未知路径返回 404 |

CLI 通过 `Authorization: Bearer <Relay 访问凭证>` 访问。入口把凭证映射到调用方标识，认证后移除该头。上游认证由 `AuthProvider` 独立生成。健康检查只允许本机或受控探针访问。开发时将容器端口绑定到宿主机回环地址，通过受控隧道访问。其他网络部署使用 TLS。

将示例中的模型名替换成项目已开通的模型。

```json
{
  "model": "MODEL_FROM_ALLOWLIST",
  "instructions": "请仅回复 OK。",
  "input": [{"role": "user", "content": "连接测试"}],
  "stream": true,
  "store": false
}
```

**请求头。** `Content-Type` 接受 `application/json` 及其字符集参数。第一版只接收未压缩的请求体。`X-Relay-Session-Key` 为可选的显式会话标识，限制为 1 至 128 个 ASCII 字母、数字、点、短横线或下划线。拒绝重复值。项目 CLI 可使用经 M0 验证的 `thread-id`。两种标识都缺失时按第 5.2 节处理。`X-Request-ID` 由服务端生成。入口按允许列表重新构造上游头。

**响应头。** 成功时校验并保留 `Content-Type` 及有效参数，设置 `Cache-Control: no-store` 和 `X-Request-ID`。部署在反向代理之后时关闭 SSE 缓冲和压缩。仅在约定的错误分支保留合法 `Retry-After`。过滤 `Set-Cookie`、内部状态头、逐跳头以及已失效的长度或编码头。收到 HTML 登录页或非 SSE 的成功响应时，在发送响应头前返回 502。

## 4. M1 原始流直通

`handler.rs` 先接入受控测试请求，启用访问控制和请求大小限制。`upstream.rs` 复用项目的 HTTP 客户端和连接池。请求经过一次 JSON 编码后调用 `stream_raw`，初期选用 `Compression::None`。

### 4.1 响应提交边界

`handler.rs` 处理校验和错误映射。`stream.rs` 管理首块预读、背压、超时和资源释放。`stream_raw` 直接返回字节流，调用方负责执行空闲超时。

1. 从首次上游发送开始计首字节时限，覆盖连接、等待响应头和首块预读。连接另受连接时限约束。认证恢复沿用原截止时间。统一处理 `ApiError` 和返回对象中的 HTTP 错误。
2. 校验 `200` 与 `text/event-stream` 后，跳过空块，等到首个非空字节块再返回下游响应。超时返回 504，提前 EOF、读取失败或错误媒体类型返回 502。失败时撤销暂存状态。SSE 注释也算字节，首个业务事件另行计时。
3. 将保留的首块接到剩余流之前，交给 `Body::from_stream`。首块和后续块共用同一观察逻辑，每块按原顺序交付一次。首块可以只有半个字符，也可以包含完整终止事件。
4. 提交 HTTP 响应头后，遇到超时或读取失败就中断流并记录原因。此时禁止重试、拼接 JSON 或合成完成事件。每次读取非空块重置上游空闲时限。因下游背压暂停读取时，由独立的总时限任务取消超时传输并回收资源。

### 4.2 完成事件与连接结束

[Fork CLI 的 SSE 循环](../codex-rs/codex-api/src/sse/responses.rs#L704) 在收到 `ResponseEvent::Completed` 后退出。上游此时可能仍未关闭连接。会话租约限制同一线程内同时进行的推理请求，全局许可限制活跃传输数。

| 信号 | 会话租约 | 传输与全局许可 |
|---|---|---|
| 完整 `response.completed` | 先提交本次请求结果并释放租约，再交付包含事件末尾的字节。保留本轮状态供工具续传 | 原样转发，直到 EOF、取消或超时后释放许可 |
| `response.failed` 或 `response.incomplete` | 按原生事件语义记录失败或中断，释放租约 | 原样交付终止事件，按传输生命周期清理 |
| 终止事件前 EOF、取消或超时 | 已提交的请求标记 `interrupted`，未提交的请求回滚 | 停止读取，释放许可 |
| 旧连接迟到的 EOF 或取消 | 按 UUID、轮次和租约编号校验，已释放的租约直接跳过 | 仅回收旧传输资源一次 |

旁路观察器按 SSE 事件边界增量识别类型，覆盖 CRLF、多行 `data:`、跨块和同块多事件。只解析完整事件的顶层类型，禁止在正文中搜索终止词。为单事件设置内存上限，超限按协议错误结束传输。转发无需等待整条事件解析完成，只有包含事件末尾的块需要在交付前完成状态更新。

**延迟 EOF 测试。** 全局并发上限至少为 2。模拟上游发送完成事件后继续保持连接 5 秒。客户端立即提交工具结果，断言第二个请求在旧连接关闭前成功进入上游。随后关闭旧连接，确认第二个租约仍有效。另测缺失终止事件、正文中出现事件名、下游停止读取和断连取消。

**可重复实验。** 测试环境中的模拟上游立即发送事件 A，等待 2 秒后发送事件 B，再关闭连接。测试客户端收到 A 后通知模拟服务解除额外屏障。若 A 到达前上游已结束，判为失败。再测试同一 UTF-8 字符跨块、多个事件同块、CRLF、空注释、半截事件和中途取消。用原始字节拼接结果与输入逐字节比较。

如需从 Windows 经本地转发端口手工检查，可使用以下 PowerShell 示例，环境变量由本机安全配置提供。测试使用合成文本。

```powershell
$body = @{
    model = $env:RELAY_TEST_MODEL
    instructions = 'Reply with three short lines.'
    input = 'Count from one to three.'
    stream = $true
    store = $false
} | ConvertTo-Json -Compress
$body | curl.exe -sS -N -D - -H "Authorization: Bearer $env:RELAY_ACCESS_TOKEN" -H 'Content-Type: application/json' -H 'X-Relay-Session-Key: win-smoke-01' --data-binary '@-' http://127.0.0.1:9000/v1/responses
```

`curl -N` 便于人工观察。自动验收以模拟服务的屏障与时间戳为准。真实 API 探针记录响应状态、媒体类型、首字节耗时、完成事件和可选状态头是否存在。可选头缺失时记录 `absent`。

## 5. 请求兼容与会话管理

### 5.1 M2 字段提取与指令兼容

使用强类型结构 `RelayRequest` 解析外层字段，内部输入项按类型标签校验。通过 `EncodedJsonBody` 编码受支持的出站字段。禁止把原始请求整体合并回输出。

| 字段 | 处理规则 |
|---|---|
| `model` | 必填，按项目支持的模型白名单校验 |
| `instructions` | 保留非空顶层指令及 `input` 内原有的 `developer`、`system` 消息。两处都缺少有效指令且 Provider 要求指令时才补默认值 |
| `input` | 接受字符串或有序输入项数组。校验消息、工具调用和输出的类型、关联 ID 与结构 |
| `tools`、`tool_choice`、`parallel_tool_calls` | 保留允许的本地工具定义与参数模式，核对指定工具是否存在。云端执行型工具超出首版范围 |
| `reasoning`、`text`、`include` | 按支持的类型和枚举校验。保留兼容的加密推理项 |
| `store`、`stream`、`prompt_cache_key` | 服务端固定为 `false`、`true` 和内部会话标识。下游无法覆盖 |
| `service_tier`、`stream_options`、`prompt_cache_options` | 首版拒绝非空选项并报告字段名 |
| `client_metadata` | 仅读取经 M0 验证的轮次字段，消费后移除。其余客户端元数据留在本地 |
| `request_country`、`access_programs` | 首版拒绝显式非空约束并返回 400 |
| `previous_response_id` | 首版要求完整历史，存在引用时返回 400 |
| 其他顶层字段 | 只丢弃已确认可忽略的扩展。未知语义返回 `400 unsupported_field`，错误包含字段名 |

[原生请求构造](../codex-rs/core/src/client.rs#L1362) 把 [基础指令](../codex-rs/core/src/context/base_instructions.rs#L46) 放在 `input` 前缀，角色为 `developer`。校验时读取消息角色和文本，兼容内部分类标记被移除的请求。对仅有顶层指令、仅有消息指令、两者并存、空白和全缺失的样本逐项断言指令内容、顺序和出现次数。

处理顺序为体积校验、结构校验、文本策略、会话识别、构造上游请求。策略拒绝的请求不创建会话。只扫描明确可读的文本槽位，如消息正文、指令和文本工具输出。使用配置化规则，匹配后返回 `400 policy_rejected` 与规则编号。错误信息省略原文。对受支持推理项的 `encrypted_content` 仅做类型和长度检查，值原样保留。其他对象中同名字段仍按所属类型校验。

路径脱敏仅替换已配置的用户目录前缀，保留相对路径、盘符语义和分隔符。对路径有执行意义的工具参数、调用 ID、代码补丁和 JSON Schema，禁止盲目字符串替换。遇到必须脱敏且无法保证可执行性的内容，返回明确的策略错误。跨平台验收在带空格和中文的目录中使用相对路径，逐次核对读取、补丁和验证命令指向同一文件。

### 5.2 M3 线程与轮次判定

`session.rs` 用 `(调用方标识, 键来源, 客户端会话键)` 查找内部 UUID。每个 UUID 记录模型、最后活动时间和当前轮次。`(UUID, turn_generation)` 对应轮次状态、受进程随机密钥保护的历史摘要和当前请求的租约编号。只保留必要元数据。每次获准进入上游的请求获得独立租约，同一轮可以依次获得多次租约。

**线程标识。** 优先使用显式 `X-Relay-Session-Key`，否则使用 M0 确认稳定且线程间唯一的 `thread-id`。两者采用相同的长度、字符和重复值校验。显式键绑定首次观察到的线程，冲突返回 `400 session_identity_conflict`。原生 [session-id 构造逻辑](../codex-rs/core/src/client.rs#L855) 可受缓存策略影响，单独的 `session-id` 不能证明线程身份。正式模式缺少稳定键返回 `400 missing_session_key`。开发模式开启 `DEV_SESSION_FALLBACK` 后可创建一次性会话，记录 `ephemeral`。

**轮次标识。** 在 M0 验证通过的版本中，读取 `x-codex-turn-metadata` 头内 JSON 的 `turn_id`，其次解析 `client_metadata["x-codex-turn-metadata"]` 的 JSON 字符串并读取同名字段。轮次标识限定为 1 至 128 字节的非空白字符串。缺失时允许按完整历史判定。两处同时存在且不一致、格式无效或超出限制时返回 `400 invalid_turn_metadata`。仅保存当前轮和最近 32 个旧轮的标识摘要，超出窗口的标识按未知标识处理。将字符串输入规范化为一条用户消息。

按下表顺序匹配。所有工具输出都必须能在本次完整历史中关联到先前调用，允许同一批多个不同 `call_id`。若收到新的工具结果，先校验调用关系，再判定轮次。

| 优先级 | 条件 | 状态变化 |
|---|---|---|
| 1 | 当前线程有未结束的推理请求 | 返回 `409 session_busy`。已收到终止事件的旧连接按第 4.2 节处理 |
| 2 | 首次、过期、模型切换或明确分叉 | 创建新 UUID 和轮次。子线程按独立线程处理 |
| 3 | 可靠的 `turn_id` 存在 | 同标识维持轮次。新标识保留 UUID 并开启新轮。命中旧轮摘要的迟到请求返回 `409 stale_turn` |
| 4 | 缺少轮次标识，历史前缀一致且新增工具结果可关联，期间没有新的用户提问 | 同轮续传。上下文片段依据 M0 样本识别 |
| 5 | 缺少轮次标识，完整历史追加真实用户提问 | 保留 UUID，递增轮次并清空旧轮状态。重复文本也算新提问 |
| 6 | 缺少轮次标识，输入与语义参数摘要相同 | 仅上一请求中断且历史一致时按重试处理。成功后重复的独立短文本按新轮处理 |
| 7 | 已确认的历史压缩或恢复 | 保留可验证的线程关联。无法证明仍在同轮时另开新轮，清空旧状态 |
| 8 | 无法关联的工具结果或无法判定的历史变更 | 返回 `400 invalid_tool_history` 或 `400 ambiguous_history`，要求完整历史或新会话键 |

历史长度仅用于辅助检查。历史缩短本身不足以证明发生分叉。缺少显式轮次时，完全相同的请求仍有歧义。摘要用于状态关联，无法保证上游只执行一次。

会话 UUID 用作内部 `prompt_cache_key`。可选的 Provider 会话关联按其正式契约启用。当前项目 API 模式通过完整历史续接。晚到的旧请求必须核对 UUID、轮次和租约编号。下游响应一律过滤 `x-codex-turn-state`，日志只写 `state_present` 布尔值。

会话表只在查找和更新时短暂持锁。按第 4.2 节释放租约，清理操作可重复执行。重启后客户端用完整历史重建。只清理空闲项，容量耗尽且全部活跃时返回 503。

## 6. M4 项目密钥轮换与错误恢复

`auth_bridge.rs` 使用带版本号的不可变快照、单许可 `Semaphore` 和短时状态锁。每个请求绑定一致的密钥与版本快照。运维侧通过受控密钥目录发布新版本。Relay 读取完整文件，验证后原子替换内存快照。挂载整个只读密钥目录，支持宿主机原子替换文件。

1. 上游首次返回 401，且响应头尚未下发时，携带请求使用的版本进入互斥区。
2. 若版本已变化，复用当前快照。否则由首个请求重新加载密钥。内容确实改变且校验通过后才递增版本。
3. 对文件未变化、读取失败或新密钥无效的情况设置短暂失败冷却，合并同一批失败请求。无新凭证时直接报告不可用。
4. 释放互斥锁后，最多发起一次认证恢复重试。若再次返回 401，按失败请求的版本标记状态，避免旧请求污染更新后的版本。
5. 就绪状态失效后由定时重载或运维轮换触发恢复探测。后台任务对新密钥串行请求 `GET /v1/models`。项目需具备模型列表读取权限，探测成功后恢复就绪。

### 6.1 各层重试预算

[原生 Provider](../codex-rs/model-provider-info/src/lib.rs#L76) 的 HTTP 请求默认最多重试 4 次，流重连默认最多 5 次。[请求重试策略](../codex-rs/codex-client/src/retry.rs#L23) 会按配置处理 5xx 和传输错误。上游认证失败映射成 502 后，使用默认配置的 CLI 可能再次提交。

| 层级 | 验收配置 | 计数口径 |
|---|---|---|
| 服务器 Fork CLI | 第 8 节将请求重试和流重连都设为 0，另用默认配置进行对照 | 一条用户指令可能引发多次合法工具续传，每个推理步骤单独计数 |
| Relay | 只有首次 401 且密钥版本更新时才允许再发 1 次。429、超时、权限错误和已提交的流均禁止自动重放 | 每个入站 HTTP 请求最多触发两次推理发送，恢复探针单独计数 |
| `EndpointSession` | Relay 专用 Provider 的最大重试次数设为 0，禁用 429、5xx 和传输重试 | 模拟上游按实际收到的请求计数 |

在受控测试中分别注入持续 401、429、502、504 和流中断。关联 CLI 推理步骤、Relay 入站请求 ID 与上游发送序号。比较零重试和默认配置的实际次数。持续认证失败时将该密钥版本标记为失效，后续请求在入口返回 503，直到恢复探针成功。

### 6.2 错误映射

| 情况 | 下游 HTTP | 公开错误码与附加头 |
|---|---|---|
| Relay 访问凭证无效 | 401 | `invalid_relay_credentials`，省略上游健康头 |
| JSON、字段、策略或历史错误 | 400 | `invalid_request`、`policy_rejected` 或 `invalid_tool_history` |
| 不支持的字段、线程或轮次标识错误 | 400 | `unsupported_field`、`missing_session_key`、`session_identity_conflict`、`invalid_turn_metadata` 或 `ambiguous_history` |
| 同会话并发或旧轮请求 | 409 | `session_busy` 或 `stale_turn` |
| 请求过大、编码不支持 | 413、415 | `payload_too_large`、`unsupported_encoding` |
| 本地并发限额 | 429 | `relay_busy`，与上游限流分别计数 |
| 上游限流 | 429 | `upstream_rate_limited`，`X-Relay-Account-Health: rate_limited` |
| 上游认证恢复失败 | 502 | `upstream_auth_invalid`，`X-Relay-Account-Health: auth_invalid` |
| 上游拒绝模型权限 | 403 | `model_access_denied`，跳过密钥重载 |
| 不可用、首字节超时、协议错误 | 503、504、502 | `unavailable`、`upstream_timeout`、`invalid_upstream_response` |

提交响应头前的错误统一返回 `{"error":{"message":"…","type":"relay_error","code":"…"},"request_id":"…"}`。上游限流及认证失败仅透传语法有效的 `Retry-After`。错误文案由本地模板生成。流中错误通过连接结束和服务端指标表达。

## 7. 运行参数与观测

下表为初始建议值，需在 6 vCPU、约 8 GiB 内存的目标机上压测后调整。镜像默认监听 `0.0.0.0:9000`，直接运行二进制时默认监听 `127.0.0.1:9000`。

| 配置 | 建议初值 | 说明 |
|---|---|---|
| `LISTEN_ADDR` | `0.0.0.0:9000` | 容器内监听地址 |
| `RELAY_ACCESS_TOKEN_FILE`、`UPSTREAM_API_KEY_FILE` | 必填 | 分别挂载下游访问密钥、上游项目密钥 |
| `ALLOWED_MODELS` | 必填 | 逗号分隔的模型名，启动时校验非空 |
| `UPSTREAM_BASE_URL` | `https://api.openai.com/v1` | 固定的上游基地址，明文 HTTP 仅允许回环测试地址 |
| `BLOCKED_TERMS`、`REDACT_PATH_PREFIXES` | 空 | 逗号分隔，按字面量匹配。需要过滤的部署应配置相应规则 |
| `DEFAULT_INSTRUCTIONS` | 按 Provider 要求配置 | 仅在第 5.1 节规定的缺失场景使用 |
| `DEV_SESSION_FALLBACK` | `false` | 仅用于缺少稳定键时的一次性联调 |
| `MAX_SSE_EVENT_BYTES` | `8388608` | 限制单个 SSE 事件的观察缓冲，按最大工具参数和并发数压测 |
| `MAX_BODY_BYTES` | `8388608` | 按实际读取量限制，覆盖分块请求 |
| `MAX_IN_FLIGHT`、`MAX_SESSIONS` | `8`、`1024` | 在读入大请求体前取得全局许可 |
| `SESSION_TTL_SECS` | `1800` | 空闲会话回收间隔依据 |
| `CONNECT_TIMEOUT_SECS`、`FIRST_BYTE_TIMEOUT_SECS` | `10`、`60` | 分别约束连接与等待首个非空数据块 |
| `STREAM_IDLE_SECS`、`TOTAL_TIMEOUT_SECS` | `90`、`900` | 原始流读取空闲和请求总时限 |
| `RELOAD_COOLDOWN_SECS`、`DRAIN_SECS` | `10`、`30` | 密钥重载失败冷却和停机排空 |

结构化日志包含 `request_id`、匿名会话关联号、`turn_generation`、`transition`、`state_present`、`status`、`first_byte_ms`、`upstream_attempts`、`duration_ms`、`bytes_out`、`end_reason`。排除 Authorization、原始用户输入、工具结果、内部轮次头值和完整请求 URL。指标只按固定的状态类别与错误码分组。

部署后观察活跃流数量、首字节耗时分布、流中断率、会话冲突数、上游 429、密钥重载次数及失败数。停机时先取消就绪，再停止接受请求，等待活跃流退出。超时后取消剩余上游请求。

## 8. M5 服务器 Fork CLI 工具验收

以下命令使用服务器的 `~/codex-build/run`。将 `IMAGE` 设置为待验收的本地标签或已拉取的镜像摘要。脚本创建临时仓库和合成密钥，在回环地址上启动模拟服务并在退出时清理测试容器。

```bash
IMAGE=ghcr.io/jhupo/codex-relay@sha256:478e0157209d5ad22789222e92ad1af06305dda548028452f7f0da79cc928738
docker pull "$IMAGE"
~/codex-build/run python3 -B codex-relay/tests/smoke.py --cli ~/codex-build/bin/codex --cli-image ubuntu:24.04
~/codex-build/run python3 -B codex-relay/tests/smoke.py --image "$IMAGE"
~/codex-build/run python3 -B codex-relay/tests/faults.py --image "$IMAGE"
~/codex-build/run python3 -B codex-relay/tests/smoke.py --cli ~/codex-build/bin/codex --cli-image ubuntu:24.04 --image "$IMAGE"
```

[工具测试](../codex-rs/codex-relay/tests/smoke.py) 仅执行预设的合成任务。`--cli-image` 模式将 CLI 置于独立只读容器，放弃 Linux capabilities，只有临时目录和测试仓库可写。Relay 容器只挂载合成密钥目录。[故障测试](../codex-rs/codex-relay/tests/faults.py) 使用独立模拟服务。下面是手工联调的 Provider 配置示例。

```toml
model_provider = "relay"
model = "MODEL_FROM_ALLOWLIST"

[model_providers.relay]
name = "Relay"
base_url = "http://127.0.0.1:9000/v1"
wire_api = "responses"
env_key = "RELAY_ACCESS_TOKEN"
supports_websockets = false
request_max_retries = 0
stream_max_retries = 0
```

在 CLI 环境设置独立的 `RELAY_ACCESS_TOKEN`。正式验收关闭 `DEV_SESSION_FALLBACK`，使用 M0 验证过的原生 `thread-id`。若该版本缺少稳定标识，用每个独立 CLI 会话专属的 `[model_providers.relay.http_headers]` 配置 `X-Relay-Session-Key`，并记录这一兼容要求。多线程场景须逐线程提供唯一键。验收前核对实际版本对这组配置的支持。

| 场景 | 操作 | 通过条件 |
|---|---|---|
| 工具在本地执行 | 在临时仓库创建 `sample.txt`，内容为 `value=1`。要求 CLI 读取、改为 `value=2`、执行命令检查并展示 `git diff` | CLI 工作区文件及命令输出符合预期，审批遵循客户端策略。容器只读且没有工作区挂载 |
| 同轮工具续传 | 连续读取、修改、验证，观察每次请求 | 同一会话关联号和轮次。模拟上游核对缓存键一致，客户端收到的头中无内部状态 |
| 新一轮 | 在同一 CLI 会话要求改为 `value=3` 并复验 | 会话稳定，轮次加一，首次请求无旧状态。迟到的前轮响应无法覆盖本轮 |
| 历史分叉 | 显式分叉或启动独立线程 | 新 UUID，隔离先前状态 |
| 历史压缩与恢复 | 触发已支持的压缩或重新打开原线程 | 验证线程关联和轮次，无法证明同轮时清空旧状态 |
| 重复提问 | 同一线程连续发送完全相同的问题 | 识别为两个轮次，工具续传保持各自轮次 |
| 缓存观察 | 对支持缓存的模型，用相同且足够长的前缀连续请求 2 至 3 轮 | 记录 `response.completed` 的 `response.usage.input_tokens_details.cached_tokens`。大于零表示观察到命中。缺失、零值和命中分别记录 |
| 中断恢复 | 生成中关闭 CLI，随后重新连接 | 上游请求被取消，活跃许可归还，下一次请求可进入 |

缓存受模型、前缀、调度和时间影响。固定会话 UUID 用于关联，缓存命中本身无法证明会话隔离正确。将缓存观测与协议正确性分开报告。

## 9. 验收计划与 M6 发布、回滚

| 阶段 | 必测场景 | 放行证据 |
|---|---|---|
| M0 | 服务器 Fork CLI 合成对话、并行工具、重复提问、恢复与压缩 | 版本、脱敏样本、标识变化和字段兼容表 |
| M1 | SSE 屏障、首块预读与回放、空流、非 SSE、超时、慢客户端、项目 API 冒烟 | 首块时序、逐字节比对、提交前 502 或 504、提交后断流和资源回收 |
| M2 | 指令组合、字段策略、嵌套工具、加密项、敏感词和中文路径 | 合成请求出站断言，指令不重复，工具指向预期文件 |
| M3 | 多线程、同轮并行工具、延迟 EOF、重复文本、压缩、分叉、过期和旧轮迟到 | 状态转换与租约断言，延迟 EOF 期间续传成功，真正的并发返回 409 |
| M4 | 32 个独立会话同时收到旧版本 401。测试时调高并发上限并使用屏障。另测密钥未变、二次 401、429、5xx 和断流 | 同批成功轮换只加载一次。按第 6.1 节核对三层次数、冷却行为和错误头 |
| M5 | 服务器 Fork CLI 读取、修改、执行命令、多轮验证与缓存观察 | 工作区差异、退出码、匿名时序和客户端版本 |
| M6 | 最终镜像启动、模拟 SSE、压力测试、重启、排空和回滚演练 | 镜像摘要、峰值内存、活跃许可回收、恢复就绪和回滚记录 |

**代码同步。** 本地修改并提交 `feat/codex-relay`，推送到 fork。服务器在 `~/codex-build/repo` 执行 `git pull --ff-only`，核对 `git rev-parse HEAD` 与目标提交。构建入口 `~/codex-build/run` 使用该 Git 工作副本和独立的构建缓存。开发验证按改动范围执行下列命令。

```bash
~/codex-build/run cargo test --locked -p codex-api --test clients
~/codex-build/run cargo test --locked -p codex-relay
~/codex-build/run cargo build --locked --release -p codex-relay
```

### 独立工作流的发布条件

[独立 workflow](../.github/workflows/codex-relay.yml) 监听 Relay、共享客户端和构建配置的变更。每次发布都执行客户端回归、Relay 单元测试和容器测试。纯文档提交无需构建镜像。

1. 对每次相关改动运行 Relay 测试。同时运行 `cargo test --locked -p codex-api --test clients`，覆盖 [原始流重试回归](../codex-rs/codex-api/tests/clients.rs#L598)。用 `cargo tree -p codex-relay` 核对依赖，补齐传输层和构建脚本的触发路径。
2. 编译 release 二进制，构建最终镜像并加载到 Runner。使用合成凭证与模拟上游运行 `/readyz`、延迟分块和断连测试。验证收到了首个事件后再放行第二个事件。
3. 全部通过后推送已测试的镜像，记录 SHA 标签对应的 digest。确认提交仍为目标分支最新版本后才将同一 digest 标为 `latest`。失败或过期的任务不得推进稳定标签。

**镜像。** [Dockerfile](../Dockerfile.relay.ci) 使用与编译机匹配的 Ubuntu 24.04，运行用户为 `65532:65532`。HTTP 客户端通过 rustls 和内置 WebPKI 根证书验证 TLS。[构建上下文](../.dockerignore) 单独放行 Release 二进制。实际接入依赖后，在最终镜像内验证动态库、glibc、CA 证书、非 root 文件权限和 TLS 连接。通过宿主机探针检查 HTTP 服务。启动容器时使用只读根文件系统，按需配置临时目录和只读密钥目录。

**发布与回滚。** 以提交 SHA 标签查找镜像，记录实际 digest。先在临时端口验证 readiness、模拟流和一条授权请求，再切换固定端口。保留上一个通过验收的 digest 和兼容配置。若新版本持续 5xx、流中断或工具闭环失败，先停止新请求，排空后恢复上一个 digest。首次上线失败时停止服务并保留脱敏证据。内存会话重启后由完整历史恢复。

## 10. 正式上游验收与部署前待确认项

- 选择有 Responses API 访问权的项目、测试模型和费用上限。真实流量测试依赖这三项。
- 明确敏感词规则、可脱敏目录和受支持的工具清单。默认使用合成测试数据验证策略。
- 记录服务器 Fork CLI 版本，确认会话头、请求编码和工具类型。按第 8 节验证线程标识与显式键配置。
- 记录 Provider 的可选状态头与缓存字段支持情况。未观察到的能力保留为待验证项。
