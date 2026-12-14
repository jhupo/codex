# codex-relay 单容器设计与验收

版本 1.4 · 2026-12-14 · `feat/codex-relay`

`codex-relay` 仅使用服务器上由本 Fork 登录的 ChatGPT OAuth 账号。服务端通过原生 `AuthManager` 读取和刷新登录，使用原生 ChatGPT Provider 发起 HTTP SSE 请求。一个进程绑定一个账号，一份会话表保存在内存里。文件读写、命令执行和审批都在发起请求的 Fork CLI 侧完成。

## 1. 调用链和代码归属

```text
服务器 Fork CLI，独立工作目录和 CLI 状态目录
  │ POST /v1/responses，入口令牌，thread-id，turn_id
  ▼
codex-relay / handler
  ├─ extractor → 请求校验和白名单 → session → 租约、UUID、当前轮状态
  ├─ auth_bridge → codex-login::AuthManager → CODEX_HOME/auth.json
  ├─ upstream → ModelProviderInfo(Chatgpt) + auth_provider_from_auth
  │    └─ ResponsesClient::stream_raw → EndpointSession → ReqwestTransport
  │         └─ ChatGPT Codex /responses
  └─ stream → 首块检查、原始 SSE 字节转发、终止事件观测
       └─ Fork CLI 执行工具 → 工具输出进入同轮下一次请求
```

| 归属 | 入口 | 职责 |
| --- | --- | --- |
| Codex 原生 | [CLI 登录](../codex-rs/cli/src/login.rs)、[AuthManager](../codex-rs/login/src/auth/manager.rs)、[文件存储](../codex-rs/login/src/auth/storage.rs) | 浏览器登录、状态查询、主动和条件刷新、磁盘重读、并发互斥与原子写回 |
| Codex 原生 | [ModelProviderInfo](../codex-rs/model-provider-info/src/lib.rs)、[认证适配](../codex-rs/model-provider/src/auth.rs)、[默认请求头](../codex-rs/login/src/auth/default_client.rs) | 选取 ChatGPT 后端，生成认证、账号和客户端标识头 |
| Codex 原生 | [会话头](../codex-rs/codex-api/src/requests/headers.rs)、[密钥检测规则](../codex-rs/secrets/src/sanitizer.rs) | 生成 `session-id`、`thread-id`，检测可识别的敏感信息 |
| Fork 对共享库的扩展 | [ResponsesClient::stream_raw](../codex-rs/codex-api/src/endpoint/responses.rs) | 从原有 `stream_encoded` 抽出 SSE 解码前的发送步骤。普通调用方继续使用原有事件解析器 |
| Relay 适配 | [handler](../codex-rs/codex-relay/src/handler.rs)、[extractor](../codex-rs/codex-relay/src/extractor.rs)、[session](../codex-rs/codex-relay/src/session.rs) | 入口鉴权、内容策略、会话和轮次映射、背压与超时 |
| Relay 适配 | [auth_bridge](../codex-rs/codex-relay/src/auth_bridge.rs)、[upstream](../codex-rs/codex-relay/src/upstream.rs)、[stream](../codex-rs/codex-relay/src/stream.rs) | 绑定登录身份、恢复失败后的健康状态、限制重发、转发原始字节 |

`codex-api` 是 Fork 自带的 Rust 传输库。`ModelProviderInfo::create_openai_provider(None)` 配合 `to_api_provider(Some(AuthMode::Chatgpt))` 选择 `https://chatgpt.com/backend-api/codex/responses`。Relay 清除项目和组织环境头，关闭上游重定向与 WebSocket。登录缺失、仅有 API Key、工作负载身份或旧版自定义上游配置都会使启动失败。

## 2. M0 服务器 Fork CLI 采样

先让服务器编译的 CLI 对接本地模拟端点。`exec` 和 `exec resume --last` 共执行两轮，生成 7 个请求和 5 份工具输出。`thread-id` 全程一致，`x-codex-turn-metadata` 中的 `turn_id` 每轮稳定，第二轮发生变化。采样请求采用 `identity` 编码，工具声明含 `function` 和 `namespace`。实际模型还会发出 `additional_tools` 开发者消息。

采样字段包括 `client_metadata`、`include`、`input`、`model`、`parallel_tool_calls`、`prompt_cache_key`、`reasoning`、`store`、`stream`、`tool_choice` 和 `tools`。指令可以位于 `input` 的开发者消息内。升级 Fork CLI 后可重新运行下方 M0 命令，核对编码、字段与轮次标识。

## 3. M1 HTTP 和 SSE

| 接口 | 语义 |
| --- | --- |
| `GET /healthz` | 进程存活 |
| `GET /readyz` | 本地登录身份、入口令牌文件与排空状态正常时为 200，其他情况为 503。探针只检查本地状态 |
| `POST /v1/responses` | 接受 `application/json`，只允许未压缩请求体，返回 HTTP SSE。请求体超限为 413，其他编码为 415 |

请求必须携带唯一的 `Authorization: Bearer <入口令牌>`。Relay 从本地文件校验该值，出站由原生 OAuth Provider 生成独立的 `Authorization`、`ChatGPT-Account-ID`。下游响应只保留 SSE 内容类型以及 Relay 生成的请求标识、缓存策略和适用的错误头。`x-codex-turn-state`、Cookie 和上游认证信息始终留在服务端。

1. 先验证上游 HTTP 200 和 `text/event-stream`，预读首个非空块。真实 ChatGPT 响应偶尔缺少内容类型，此时仅在识别到 `event:`、`data:` 或 `:` 前缀后补齐类型，允许前缀跨块。错误类型、空流或无法识别的无类型流返回 502，首块超时返回 504。
2. 提交 200 后按原始顺序转发字节，单槽通道限制预读。注释可以随首块转发，只有完整的 `data` 事件才会触发终止判定。已提交的流发生错误时中断传输，禁止重放或追加 JSON。
3. `response.completed` 释放会话租约。`response.failed` 和 `response.incomplete` 释放租约并标记中断。全局传输许可一直保留至 EOF、取消或超时。这样 CLI 能在上个连接延迟关闭时立刻续传工具结果。

## 4. M2 请求策略

- 保留 `model`、`instructions`、`input`、`tools`、`tool_choice`、`parallel_tool_calls`、`reasoning`、`text` 和 `include`。字符串输入规范为用户消息。优先保留原始指令或非空开发者、系统消息，全部缺失时补 `DEFAULT_INSTRUCTIONS` 或内置默认指令。
- 统一写入 `stream=true`、`store=false` 与内部 UUID 生成的 `prompt_cache_key`。`client_metadata` 只用于本地取轮次。未知顶层可选字段默认丢弃，告警只记数量。`STRICT_FIELDS=true` 时拒绝未知字段。非空 `previous_response_id` 和云端工具始终拒绝。
- 支持本地 `function`、`custom` 及一层 `namespace`，校验 `additional_tools`、工具结果类型和非空 `call_id`，拒绝同一请求中的重复结果。允许历史截短后只携带工具输出。
- 使用 `BLOCKED_TERMS` 和原生 `codex_secrets` 规则检查文本、工具参数及输出，命中返回 400。`reasoning.encrypted_content` 按不透明字符串保留。路径、命令和补丁按原文传递。

## 5. M3 会话与轮次

会话键优先取 `X-Relay-Session-Key`，其次取 `thread-id`。默认缺失返回 400，开发开关 `DEV_SESSION_FALLBACK=true` 会为每个无标识请求生成独立临时会话。映射表使用进程随机密钥散列索引，仅保存当前轮所需状态。

| 条件 | 处理 |
| --- | --- |
| 新会话、模型切换、过期后重建 | 分配新 UUID，同时用于 `session-id`、`thread-id` 和 `prompt_cache_key` |
| 相同 `turn_id` | 延续当前轮，首次收到有效的 `x-codex-turn-state` 后锁定该值 |
| `turn_id` 改变 | 复用会话 UUID，轮次递增，清空旧状态并接受新值 |
| 缺少 `turn_id` | 末项为 `function_call_output` 或 `custom_tool_call_output` 时续轮，其余开新轮 |
| 头部与请求体轮次冲突、同一显式键关联不同线程 | 返回 400 |
| 会话已有活动请求 | 返回 409 `session_busy`。提交前失败回滚租约，提交后异常结束标记中断 |

只淘汰空闲项。容器重启后映射重新建立。`state_sent` 和 `state_present` 分别记录出站是否带状态、上游响应是否下发状态。日志包含会话 UUID、轮次、转换类型、耗时、尝试次数和结束原因，省略原始状态、正文和登录凭证。

## 6. M4 OAuth 恢复和错误契约

`AuthManager` 使用文件存储、`ForcedLoginMethod::Chatgpt` 和仅含 `AuthMode::Chatgpt` 的允许列表。每次发送前重读登录并核对启动时绑定的账号和用户，随后调用原生 `auth()`。账号发生变化时就绪检查失败，恢复同一账号的有效登录后可重新就绪。

Fork CLI 与 Relay Provider 的请求和流重试预算均为 0。首次上游 401 在 Relay 恢复锁内核对发送时的凭证版本，再调用 `refresh_token_if_unchanged`。原生刷新锁负责仲裁并发刷新和磁盘写回。已拿到更新凭证的排队请求直接复用，每个请求最多再发送一次。恢复任务独立于下游连接，避免客户端取消打断刷新写回。临时刷新错误进入冷却，永久失败或再次 401 会阻止相同失败版本继续使用。

| 情况 | 响应 |
| --- | --- |
| 入口令牌校验失败 | 401 `invalid_relay_credentials` |
| 全局许可耗尽 | 429 `relay_busy` |
| 上游限流 | 429，`X-Relay-Account-Health: rate_limited` |
| 上游 401 恢复失败或重发后仍 401 | 502，`X-Relay-Account-Health: auth_invalid`，后续不可用期间为 503 |
| 请求格式或模型权限错误 | 按情况返回 400 或 403 |

上游 429 和最终 401 可附带通过格式校验的 `Retry-After`。其他传输异常或 5xx 直接映射错误，禁止自动重放。

## 7. M5 服务器部署与验收

服务器已有 Fork CLI 的 ChatGPT 登录。`CODEX_HOME` 整个目录以可读写方式挂载，容器用户与目录所有者一致，原生存储可在同目录创建临时文件并原子替换 `auth.json`。入口令牌由部署方生成，单独以只读文件挂载。CLI 使用独立的状态目录，只需持有入口令牌。

```bash
export CODEX_HOME="$HOME/codex-build/data/codex"
"$HOME/codex-build/bin/codex" login status
# RELAY_TOKEN_PATH 指向预先创建的入口令牌文件，IMAGE 指向已验收的镜像。
docker run --rm --read-only --user "$(id -u):$(id -g)" \
  -p 127.0.0.1:9000:9000 \
  -v "$CODEX_HOME:/data/codex:rw" -v "$RELAY_TOKEN_PATH:/run/relay-access:ro" \
  -e RELAY_ACCESS_TOKEN_FILE=/run/relay-access -e ALLOWED_MODELS=gpt-5.6-luna \
  "$IMAGE"
```

如果服务器通过出口代理连接 ChatGPT，容器需要继承服务器可用的代理设置。端口示例使用 9000，实测临时端口为 19027。下游 Fork CLI 的独立配置如下，`RELAY_ACCESS_TOKEN` 只用于 CLI 到 Relay 的访问控制。

```toml
model_provider = "relay"
model = "gpt-5.6-luna"
web_search = "disabled"

[model_providers.relay]
name = "Relay"
base_url = "http://127.0.0.1:9000/v1"
wire_api = "responses"
env_key = "RELAY_ACCESS_TOKEN"
supports_websockets = false
request_max_retries = 0
stream_max_retries = 0
```

| 运行配置 | 默认值或约束 |
| --- | --- |
| `CODEX_HOME`、`RELAY_ACCESS_TOKEN_FILE`、`ALLOWED_MODELS` | 登录目录、入口令牌文件、逗号分隔的模型白名单。镜像默认登录目录 `/data/codex` |
| `LISTEN_ADDR` | 程序默认 `127.0.0.1:9000`，镜像内 `0.0.0.0:9000` |
| `MAX_IN_FLIGHT`、`MAX_SESSIONS`、`SESSION_TTL_SECS` | 8、1024、1800。延迟 EOF 会短暂占用多个许可，并发测试设为 36 |
| `MAX_BODY_BYTES`、`MAX_SSE_EVENT_BYTES` | 各 8 MiB |
| `CONNECT_TIMEOUT_SECS`、`FIRST_BYTE_TIMEOUT_SECS`、`STREAM_IDLE_SECS`、`TOTAL_TIMEOUT_SECS` | 10、60、90、900 秒 |
| `RELOAD_COOLDOWN_SECS`、`DRAIN_SECS` | 临时刷新错误冷却 10 秒，退出排空 30 秒 |

### 验收记录

- 真实 ChatGPT OAuth，业务版本 `21992a10b4`，服务器 Fork CLI，模型 `gpt-5.6-luna`。最小请求返回 HTTP 200、`text/event-stream`、`OK` 和 `response.completed`，首包 1.33 秒。
- 两轮真实 CLI 工具任务共 7 次请求，第一轮 5 次、第二轮 2 次，全部一次发送成功并收到完成事件。两轮共用同一 UUID，各轮首个请求清空状态，后续请求携带已捕获的状态。CLI 侧 `sample.txt` 从 `value=1` 改为 `value=2` 再到 `value=3`，通过 `git diff` 验证。CLI 汇总的 `cached_input_tokens` 分别为 30,208 和 38,016。
- 回环模拟测试使用临时合成登录和测试证书。覆盖仅有 API Key 时拒绝启动、账号固定、32 个同时返回的 401 只刷新一次且各重发一次、持续 401、429、超时、取消、缺失内容类型、严格字段模式和延迟 EOF。测试中的强制刷新使用合成凭证。
- 容器内 `ldd` 检查确认 `libssl.so.3` 和 `libcrypto.so.3` 均可解析。模型 HTTP 传输指定 rustls，原生依赖仍动态链接 OpenSSL，运行镜像使用 Ubuntu 24.04。

## 8. M6 构建、发布和回滚

本地修改并提交到 `feat/codex-relay`，推送后服务器在仓库根目录运行 `../run git pull --ff-only`。服务器的 `../run` 加载构建环境并进入 `codex-rs`。以下命令使用服务器已编译的 Fork CLI 和待验证镜像。

```bash
../run cargo fmt -p codex-relay -- --check
../run cargo clippy --locked -p codex-relay --all-targets --no-deps -- -D warnings
../run cargo test --locked -p codex-api --test clients
../run cargo test --locked -p codex-model-provider --lib auth_refresh_tests
../run cargo test --locked -p codex-relay
../run python3 -B codex-relay/tests/smoke.py --cli "$HOME/codex-build/bin/codex" --cli-image ubuntu:24.04
../run python3 -B codex-relay/tests/smoke.py --image "$IMAGE"
../run python3 -B codex-relay/tests/faults.py --image "$IMAGE"
../run python3 -B codex-relay/tests/smoke.py --cli "$HOME/codex-build/bin/codex" --cli-image ubuntu:24.04 --image "$IMAGE"
```

[独立工作流](../.github/workflows/codex-relay.yml) 在 Runner 上测试、编译 release 二进制，由 [Dockerfile.relay.ci](../Dockerfile.relay.ci) 打包。动态库检查、[冒烟测试](../codex-rs/codex-relay/tests/smoke.py) 和[故障测试](../codex-rs/codex-relay/tests/faults.py) 通过后推送完整提交 SHA 标签。仅分支当前头提交可将同一镜像摘要晋升为 `latest`。回滚时指定已通过 OAuth 验收的旧 SHA 或镜像摘要，复用同一登录目录并重新检查就绪状态。
