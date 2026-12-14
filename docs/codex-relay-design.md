# codex-relay 单容器设计与验收方案

版本 1.0 · 2026-12-14 · 设计基线 `feat/codex-relay@42e7c8e` · 状态为待实现

## 1. 交付目标与现状

让 Windows 原版 Codex CLI 通过一个 Rust 容器访问正式授权的 Responses API。Windows 负责读取工作区、请求审批、执行工具和回传结果。Relay 只处理 HTTP 请求、流式响应和会话关联。第一版采用单实例、单上游项目、HTTP SSE，暂缓 `codex-router`、多账户调度和 WebSocket。

**当前最需要验证的是首个 SSE 事件能否在上游结束前到达 Windows。** 现有 `stream_raw` 已通过模拟传输测试。当前镜像执行空 `main()` 后退出，尚无可调用的 HTTP 服务。

| 能力 | 基线证据 | 下一项验收 |
|---|---|---|
| 独立构建与发布 | 已验证分支推送、缓存恢复、GHCR 双标签、服务器拉取和空壳退出 | 实际镜像启动后通过就绪检查与流式探针 |
| 原始流 | `codex-api` 的 `clients` 测试在服务器通过 13 项，含一次失败后保留 SSE 字节的回归测试 | 延迟分块、首字节、断连取消、实际 API 请求 |
| 原生 CLI 登录 | 历史验证只覆盖 CLI 登录状态 | Relay 独立验证项目 API 权限和模型访问 |
| Relay 业务 | `codex-relay` 仅有入口，测试数为 0 | 以下 M1 至 M4 均待完成 |

本文选用服务端专用的项目 API 凭证。Windows 持有独立的 Relay 访问凭证。个人 ChatGPT 登录文件留在原生 CLI 环境，容器只读取专用密钥文件。`CODEX_HOME` 目前仅出现在镜像环境变量中，建议接入服务时移除该默认值。此方案的 401 恢复针对项目密钥轮换，认证模型与个人 OAuth 刷新有区别。

## 2. 源码复用与调用边界

每次改动先定位现有入口、调用方和测试。新代码集中在 `codex-rs/codex-relay/src/`。涉及共享库的改动单独提交并补调用方回归测试。

| 现有代码 | 复用点 |
|---|---|
| [Relay 入口](../codex-rs/codex-relay/src/main.rs) 与 [依赖清单](../codex-rs/codex-relay/Cargo.toml) | 注册配置、共享客户端、Axum 路由、退出信号。依赖版本优先继承 Workspace |
| [ResponsesClient](../codex-rs/codex-api/src/endpoint/responses.rs) | `stream_raw(EncodedJsonBody, HeaderMap, Compression)` 返回 `StreamResponse`，现有 `stream_encoded` 也调用它 |
| [EndpointSession](../codex-rs/codex-api/src/endpoint/session.rs) | `stream_encoded_json_with` 准备请求，按 Provider 策略调度重试，每次分发调用 `apply_auth` 和 `transport.stream` |
| [认证接口](../codex-rs/codex-api/src/auth.rs) 与 [Provider](../codex-rs/codex-client/src/provider.rs) | 复用 `AuthProvider`、固定上游地址、请求策略和 `stream_idle_timeout` |
| [请求头助手](../codex-rs/codex-api/src/requests/headers.rs) | `build_session_headers` 使用 `session-id` 和 `thread-id`。仅在目标 Provider 明确支持时发送 |
| [原生 SSE 处理](../codex-rs/codex-api/src/sse/responses.rs) 与 [客户端测试](../codex-rs/codex-api/tests/clients.rs) | 参考超时、错误与模拟传输。原始流路径自行承担空闲超时和取消 |
| [CLI Provider 配置](../codex-rs/model-provider-info/src/lib.rs) | 实测 Windows 客户端所用版本的 `base_url`、`env_key`、`wire_api` 和传输开关 |

```mermaid
sequenceDiagram
    participant W as Windows Codex CLI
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
    H->>S: 核对代次并记录可选的本轮状态
    H-->>W: 允许的响应头与 SSE 字节流
    W->>W: 本地批准并执行工具
    W->>H: 携带工具结果的下一次请求
```

`Provider` 的基地址由部署配置固定，默认 `https://api.openai.com/v1`。现有客户端追加 `/responses`。启动测试断言请求路径恰为 `/v1/responses`。拒绝下游指定上游地址、账户、转发代理或鉴权头。跨域重定向按错误处理。

## 3. HTTP 契约

| 路由 | 成功响应 | 约束 |
|---|---|---|
| `GET /healthz` | `200 {"status":"ok"}` | 只判定进程存活 |
| `GET /readyz` | `200` 或 `503` | 检查本地配置、密钥可读性、停机状态和已知失效状态。探针不消耗推理额度 |
| `POST /v1/responses` | `200 text/event-stream` | 仅接收经过认证的 JSON 请求。其他方法返回 405，未知路径返回 404 |

Windows 通过 `Authorization: Bearer <Relay 访问凭证>` 访问。入口把凭证映射到调用方标识，认证后移除该头。上游认证由 `AuthProvider` 独立生成。健康检查只允许本机或受控探针访问。开发时将容器端口绑定到宿主机回环地址，通过受控隧道访问。其他网络部署使用 TLS。

**请求示例**。下列模型名由测试环境替换成项目已开通的模型。

```json
{
  "model": "MODEL_FROM_ALLOWLIST",
  "instructions": "请仅回复 OK。",
  "input": [{"role": "user", "content": "连接测试"}],
  "stream": true,
  "store": false
}
```

**请求头。** `Content-Type` 接受 `application/json` 及其字符集参数。第一版只接收未压缩的请求体。`X-Relay-Session-Key` 为可选的显式会话标识，限制为 1 至 128 个 ASCII 字母、数字、点、短横线或下划线。拒绝重复值。`X-Request-ID` 由服务端生成。入口按允许列表重新构造上游头。

**响应头。** 成功时校验并保留 `Content-Type` 及有效参数，设置 `Cache-Control: no-store` 和 `X-Request-ID`。部署在反向代理之后时关闭 SSE 缓冲和压缩。仅在约定的错误分支保留合法 `Retry-After`。过滤 `Set-Cookie`、内部状态头、逐跳头以及已失效的长度或编码头。收到 HTML 登录页或非 SSE 的成功响应时，在发送响应头前返回 502。

## 4. M1 原始流直通

`handler.rs` 先接入受控测试请求，启用访问控制和请求大小限制。`upstream.rs` 复用项目的 HTTP 客户端和连接池。请求经过一次 JSON 编码后调用 `stream_raw`，初期选用 `Compression::None`。

1. 在收到上游响应头前处理 `ApiError`，同时检查成功返回对象中的 HTTP 状态。以实际传输实现为准，两种返回路径共用一套错误映射。
2. 校验状态和媒体类型后，用 `Body::from_stream` 消费 `StreamResponse.bytes`。每次下游拉取才继续读取。保留 SSE 字节顺序，允许网络层合并或拆分分块。
3. 首包、空闲和总时限分别计时。空闲计时由收到的非空字节重置。下游断开时释放上游流、并发许可和会话租约。并发许可随响应体存活。
4. HTTP 响应头提交后遇到超时或读取错误，终止流并记录原因。禁止重放已输出内容、拼接 JSON 错误页或合成 `response.completed`。
5. 转发路径不收集完整响应。测试客户端独立解析 SSE，统计完成事件、工具调用和缓存用量。生产日志只记录时间、状态和计数。

**可重复实验。** 本地模拟上游立即发送事件 A，等待 2 秒后发送事件 B，再关闭连接。测试客户端收到 A 后通知模拟服务解除额外屏障。若 A 到达前上游已结束，判为失败。再测试同一 UTF-8 字符跨块、多个事件同块、CRLF、空注释、半截事件和中途取消。用原始字节拼接结果与输入逐字节比较。

Windows 通过已建立的本地转发端口进行开发验证。以下 PowerShell 示例在服务实现后使用，环境变量由本机安全配置提供。测试使用合成文本。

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

## 5. M2 字段提取与会话管理

### 5.1 extractor.rs

使用强类型结构 `RelayRequest` 解析外层字段。内部输入项优先复用项目协议类型，遇到协议无法无损表达的可扩展字段时，用带类型标签的封装保留原值。输出由 `UpstreamRequest` 重新序列化。禁止把原始请求整体合并回输出。

| 字段 | 处理规则 |
|---|---|
| `model` | 必填，按项目支持的模型白名单校验 |
| `instructions` | 缺失、空或全空白时填入配置的默认指令。默认指令本身必须非空 |
| `input` | 接受字符串或有序输入项数组。校验消息、工具调用和输出的类型、关联 ID 与结构 |
| `tools`、`tool_choice`、`parallel_tool_calls` | 保留允许的本地工具定义与参数模式，核对指定工具是否存在。云端执行型工具超出首版范围 |
| `reasoning`、`text`、`include` | 按支持的类型和枚举校验。保留兼容的加密推理项 |
| `store`、`stream`、`prompt_cache_key` | 服务端固定为 `false`、`true` 和内部会话标识。下游无法覆盖 |
| 其余顶层字段 | 省略未知扩展字段。对 `previous_response_id` 等会改变上下文语义的引用显式返回 400，并要求提交完整历史 |

处理顺序为体积校验、结构校验、文本策略、会话识别、构造上游请求。策略拒绝的请求不创建会话。只扫描明确可读的文本槽位，如消息正文、指令和文本工具输出。使用配置化规则，匹配后返回 `400 policy_rejected` 与规则编号。错误信息省略原文。对受支持推理项的 `encrypted_content` 仅做类型和长度检查，值原样保留。其他对象中同名字段仍按所属类型校验。

路径脱敏仅替换已配置的用户目录前缀，保留相对路径、盘符语义和分隔符。对路径有执行意义的工具参数、调用 ID、代码补丁和 JSON Schema，禁止盲目字符串替换。遇到必须脱敏且无法保证可执行性的内容，返回明确的策略错误。Windows 验收包含带空格和中文的目录。

### 5.2 session.rs

一级键为 `(调用方标识, 客户端会话键)`。值为内部随机 UUID、模型、最后活动时间和当前轮次。二级键为 `(内部 UUID, turn_generation)`。值包含请求摘要、历史长度、前缀摘要、可选 `Arc<OnceLock<String>>` 和活跃请求标记。内存只保留摘要与必要元数据。使用带进程随机密钥的摘要区分历史，避免记录原始消息。

显式键优先。开发模式可从经过校验的 `session-id` 或 `thread-id` 获取稳定标识。两者均缺失时创建一次性会话并记录 `ephemeral`。正式模式要求稳定标识。禁止所有请求共享一个固定键。若客户端只能发送固定配置头，每个独立测试会话分配不同的显式键。

| 判断顺序 | 条件 | 状态变化 |
|---|---|---|
| 1 | 同一会话已有请求在传输 | 返回 `409 session_busy`，其他会话继续处理 |
| 2 | 首次、过期、模型切换、历史缩短或已知前缀发生分叉 | 新 UUID、新轮次、新状态槽 |
| 3 | 输入与语义参数摘要相同 | 视为同轮重试，复用轮次。相同摘要不保证上游执行恰好一次 |
| 4 | 新增历史含新 `user` 消息 | 保留 UUID，递增轮次，分配新状态槽 |
| 5 | 追加与历史调用 ID 匹配的 `function_call_output` 或 `custom_tool_call_output` | 保留 UUID 和轮次，支持同批多个工具结果 |
| 6 | 工具结果无法关联或请求存在歧义 | 返回 `400 invalid_tool_history` 或要求显式新会话 |

将字符串输入规范化为一条用户消息。先比对历史前缀，再检查新增项和 `input.last()`。客户端重复发送相同短文本时，仅凭请求体无法区分新轮与重试，支持显式轮次标识消除歧义。若 CLI 每轮只发送增量历史，要求客户端适配完整历史后再启用跨轮关联。

会话 UUID 用作内部 `prompt_cache_key`。可选的 Provider 会话关联按其正式契约启用。若启用内部轮次头，首次返回的有效值只写入当前轮次，后续请求仅在同一轮读取。晚到的旧请求必须核对 UUID、轮次和租约编号。下游响应一律过滤 `x-codex-turn-state`，日志只写 `present`、`captured` 或 `absent`。用模拟上游断言值一致。公开 API 缺少该头时仍能通过完整历史续接。

会话表只在查找和更新时短暂持锁。响应体持有租约，结束、超时和取消时释放。首包前失败回滚暂存状态；已发送数据后中断标记为 `interrupted`。重启后客户端用完整历史重建。只清理空闲项，容量耗尽且全部活跃时返回 503。

## 6. M3 凭证轮换与错误恢复

`auth_bridge.rs` 持有项目 API 密钥的只读快照、`AtomicU64` 版本和 `tokio::sync::Mutex<()>`。每个请求绑定一致的密钥与版本快照。运维侧通过受控密钥目录发布新版本。Relay 读取完整文件，验证后原子替换内存快照。挂载整个只读密钥目录，支持宿主机原子替换文件。

1. 上游首次返回 401，且响应头尚未下发时，携带请求使用的版本进入互斥区。
2. 若版本已变化，复用当前快照。否则由首个请求重新加载密钥。内容确实改变且校验通过后才递增版本。
3. 对文件未变化、读取失败或新密钥无效的情况设置短暂失败冷却，合并同一批失败请求。无新凭证时直接报告不可用。
4. 释放互斥锁后，最多发起一次认证恢复重试。若再次返回 401，按失败请求的版本标记状态，避免旧请求污染更新后的版本。
5. 就绪状态失效后由定时重载或运维轮换触发恢复探测。限制为一个探测请求。成功后恢复就绪。

底层 `EndpointSession` 已有重试策略。首版在 Relay 专用 Provider 关闭隐式重试，验证实际发送次数。429 立即透传给调用端。传输超时且无法判断上游是否已接收请求时，交由客户端判断是否重试。

| 情况 | 下游 HTTP | 公开错误码与附加头 |
|---|---|---|
| Relay 访问凭证无效 | 401 | `invalid_relay_credentials`，省略上游健康头 |
| JSON、字段、策略或历史错误 | 400 | `invalid_request`、`policy_rejected` 或 `invalid_tool_history` |
| 同会话并发 | 409 | `session_busy` |
| 请求过大、编码不支持 | 413、415 | `payload_too_large`、`unsupported_encoding` |
| 本地并发限额 | 429 | `relay_busy`，与上游限流分别计数 |
| 上游限流 | 429 | `upstream_rate_limited`，`X-Relay-Account-Health: rate_limited` |
| 上游认证恢复失败 | 502 | `upstream_auth_invalid`，`X-Relay-Account-Health: auth_invalid` |
| 上游拒绝模型权限 | 403 | `model_access_denied`，跳过密钥重载 |
| 不可用、首包超时、协议错误 | 503、504、502 | `unavailable`、`upstream_timeout`、`invalid_upstream_response` |

首包前的错误统一返回 `{"error":{"message":"…","type":"relay_error","code":"…"},"request_id":"…"}`。上游限流及认证失败仅透传语法有效的 `Retry-After`。错误文案由本地模板生成。流中错误通过连接结束和服务端指标表达。

## 7. 运行参数与观测

下表为初始建议值，需在 6 vCPU、约 8 GiB 内存的目标机上压测后调整。当前镜像只声明了监听地址和 `CODEX_HOME`。

| 配置 | 建议初值 | 说明 |
|---|---|---|
| `LISTEN_ADDR` | `0.0.0.0:9000` | 容器内监听地址 |
| `RELAY_ACCESS_TOKEN_FILE`、`UPSTREAM_API_KEY_FILE` | 必填 | 分别挂载下游访问密钥、上游项目密钥 |
| `ALLOWED_MODELS`、`DEFAULT_INSTRUCTIONS` | 必填 | 启动时校验非空 |
| `DEV_SESSION_FALLBACK` | `false` | Windows 联调期间按需开启 |
| `MAX_BODY_BYTES` | `8388608` | 按实际读取量限制，覆盖分块请求 |
| `MAX_IN_FLIGHT`、`MAX_SESSIONS` | `8`、`1024` | 在读入大请求体前取得全局许可 |
| `SESSION_TTL_SECS` | `1800` | 空闲会话回收间隔依据 |
| `CONNECT_TIMEOUT_SECS`、`FIRST_BYTE_TIMEOUT_SECS` | `10`、`60` | 分别约束连接与等待首个有效数据块 |
| `STREAM_IDLE_SECS`、`TOTAL_TIMEOUT_SECS` | `90`、`900` | 原始流读取空闲和请求总时限 |
| `RELOAD_COOLDOWN_SECS`、`DRAIN_SECS` | `10`、`30` | 密钥重载失败冷却和停机排空 |

结构化日志包含 `request_id`、匿名会话关联号、`turn_generation`、`transition`、`state_present`、`status`、`first_byte_ms`、`duration_ms`、`bytes_out`、`end_reason`。排除 Authorization、原始用户输入、工具结果、内部轮次头值和完整请求 URL。指标只按固定的状态类别与错误码分组。

部署后观察活跃流数量、首字节耗时分布、流中断率、会话冲突数、上游 429、密钥重载次数及失败数。停机时先取消就绪，再停止接受请求，等待活跃流退出。超时后取消剩余上游请求。

## 8. M4 Windows 真机验收

使用隔离的 CLI 配置目录和临时 Git 仓库。记录 CLI 版本、模型、镜像摘要、提交 SHA、请求 ID 和测试时间。下列配置为联调样例，使用本机回环转发端口。运行前用实际安装版本核对配置字段。

```toml
model_provider = "relay"
model = "MODEL_FROM_ALLOWLIST"

[model_providers.relay]
name = "Relay"
base_url = "http://127.0.0.1:9000/v1"
wire_api = "responses"
env_key = "RELAY_ACCESS_TOKEN"
supports_websockets = false
```

在 Windows 设置独立的 `RELAY_ACCESS_TOKEN`。首次联调启用开发会话回退，观察客户端能否提供跨轮稳定标识。若存在模型发现、压缩请求、历史压缩或其他额外端点，记录实际请求与状态码，单独评估兼容性。首版只承诺测试通过的 HTTP 路径。

| 场景 | 操作 | 通过条件 |
|---|---|---|
| 工具在本地执行 | 在临时仓库创建 `sample.txt`，内容为 `value=1`。要求 CLI 读取、改为 `value=2`、执行 PowerShell 检查并展示 `git diff` | Windows 文件及命令输出符合预期，审批遵循客户端策略。容器只读且没有工作区挂载 |
| 同轮工具续传 | 连续读取、修改、验证，观察每次请求 | 同一会话关联号和轮次。模拟上游核对内部状态值一致，客户端收到的头中无内部状态 |
| 新一轮 | 在同一 CLI 会话要求改为 `value=3` 并复验 | 会话稳定，轮次加一，首次请求无旧状态。迟到的前轮响应无法覆盖本轮 |
| 历史分叉 | 回退历史或启动独立会话 | 新 UUID，隔离先前状态 |
| 缓存观察 | 对支持缓存的模型，用相同且足够长的前缀连续请求 2 至 3 轮 | 记录 `response.completed` 的 `response.usage.input_tokens_details.cached_tokens`。大于零表示观察到命中。缺失、零值和命中分别记录 |
| 中断恢复 | 生成中关闭 CLI，随后重新连接 | 上游请求被取消，活跃许可归还，下一次请求可进入 |

缓存受模型、前缀、调度和时间影响。固定会话 UUID 用于关联，缓存命中本身无法证明会话隔离正确。将缓存观测与协议正确性分开报告。

## 9. 测试、发布与回滚

| 阶段 | 必测场景 | 放行证据 |
|---|---|---|
| M1 | 模拟 SSE 屏障、字节完整性、200 非 SSE、首字节超时、断连取消、项目 API 冒烟 | 时序记录、响应头允许列表和脱敏测试结果 |
| M2 | 白名单、默认值、嵌套工具 JSON、加密项、敏感词、中文路径、重试、分叉、同会话并发、过期回收 | 单元测试和模拟上游收到的合成请求断言 |
| M3 | 32 个独立会话同时收到旧版本 401。测试时提高并发上限，设置屏障。另测密钥未变、二次 401、429 与流中断 | 成功轮换场景仅一次加载，每请求最多两次发送。失败场景无重载风暴，错误头符合契约 |
| M4 | Windows 多轮工具闭环、容器重启、缓存观测、终止排空 | Windows 差异、命令退出码、匿名时序、容器摘要和已知限制 |

**代码同步。** 本地修改并提交 `feat/codex-relay`，推送到 fork。服务器在 `~/codex-build/repo` 执行 `git pull --ff-only`，核对 `git rev-parse HEAD` 与目标提交。构建入口 `~/codex-build/run` 使用该 Git 工作副本和独立的构建缓存。开发验证按改动范围执行下列命令。

```bash
~/codex-build/run cargo test --locked -p codex-api --test clients
~/codex-build/run cargo test --locked -p codex-relay
~/codex-build/run cargo build --locked --release -p codex-relay
```

**流水线。** [独立 workflow](../.github/workflows/codex-relay.yml) 当前只测试并构建 Relay。修改共享客户端时额外执行相关测试。依赖接入后检查 `cargo tree -p codex-relay`，确认实际依赖图。若修改共享传输层或构建脚本，补齐独立 workflow 的路径过滤。保留上游 workflow 文件。文档路径本身不触发镜像发布。

**镜像。** [Dockerfile](../Dockerfile.relay.ci) 使用 distroless 非 root 基础镜像。[构建上下文](../.dockerignore) 单独放行 Release 二进制。实际接入依赖后，在最终镜像内验证动态库、glibc、CA 证书、非 root 文件权限和 TLS 连接。通过宿主机探针检查 HTTP 服务。启动容器时使用只读根文件系统，按需配置临时目录和只读密钥目录。

**发布与回滚。** 以提交 SHA 标签查找镜像，记录实际 digest。先在临时端口验证 readiness、模拟流和一条授权请求，再切换固定端口。保留上一个通过验收的 digest 和兼容配置。若新版本持续 5xx、流中断或工具闭环失败，先停止新请求，排空后恢复上一个 digest。首次上线失败时停止服务并保留脱敏证据。内存会话重启后由完整历史恢复。

## 10. 实施前需要确定的参数

- 选择有 Responses API 访问权的项目、测试模型和费用上限。真实流量测试依赖这三项。
- 明确敏感词规则、可脱敏目录和受支持的工具清单。默认使用合成测试数据验证策略。
- 记录 Windows 原版 CLI 版本，确认会话头、请求编码和工具类型。若客户端缺少稳定标识，先确定明确的会话传递方式。
- 记录 Provider 的可选状态头与缓存字段支持情况。未观察到的能力保留为待验证项。
