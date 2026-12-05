# RS 网关 ChatGPT 单号多出口 IP（Pro 10 / ProLite 5）— 冻结契约 v4（v3 + §13–§17）

> 设计方 claude-opus-5-5（只读）。基线：RS `05c1cf0d3`（`rs-source`，分支 `feat/openai-multi-egress`），管理栈 `mgmt-source@2ea12cf`（线上逐字节快照），插件 `4bcff2c`。
> 输入：用户决定 A1–A3、主控修订 A5–A8、Sol R1/R2、主控简化提案 S1–S8。RS 路径相对 `backend/crates/`，`文件:行` 均已核对，推断标 [I]。本文自包含，取代 v1/v2。

## Context
用户要求参考 sub2api 的单号多代理：RS 的 OpenAI OAuth 账号拥有多个固定 IPv6 出口。新导入的 Pro 共 10 个、ProLite 共 5 个，均含主出口（A1）；插件导入和适配器 M9 外购号导入都适用（A2）；代理池扩到 4096 个随机 IPv6（A3/A5）。

现状：账号只有单个 `outbound_proxy`（`gateway-core/src/account/model.rs:902`），连接身份 = 凭据版本 + 主代理 URL（`gateway-core/src/account/upstream.rs:21-50`）。

v2 的 8 个 Blocker 都源于结构：补齐嵌在导入关键路径里、附加出口做成已保存代理、库内用触发器串行、新增 coordinator 决策、Live 走多出口。v3 按 S1–S8 重构：附加出口放进独立表，只增不改；补齐改为导入之外的异步对账；coordinator 与现有写路径都不改；插件与适配器零改动。

硬约束不变：IPv6 永久归属、不跨号复用；有组账号永不直连；统一 RS 原生 OAuth；零中断蓝绿；可冷回退；不批量改存量账号。

## 0. 结论摘要
1. **数据**：0068 只新建 3 张表（成员、提交回执、设置）。无触发器、无外键，不改现有表，迁移不在现有表上取锁。
2. **写入**：唯一写者是新的 egress 服务，经 `POST /api/admin/accounts/egress/commit`（`x-api-key`）写入。锁序与现有管理写一致：bump `runtime_settings` → 账号行 `FOR UPDATE` → 插成员 → 回执与审计。只增，不碰 `provider_accounts` 的任何列。
3. **运行时**：主出口与 CAS 身份不变。
   - 请求路径（Responses/Chat/Images/Search/Messages）按“请求钉住 → 续接归属 → 粘滞 → 最少在途”选成员。
   - 维护、OAuth、Live、插件上游适配器只走主出口。
   - 钉住表以 request_id 为键，放在 provider 本地，coordinator 零改动。
4. **永不直连**：有组账号主出口不可用时不可选。所有拨号点经 `egress::dial_proxy` 拿到阻断哨兵，由 gateway-egress 拒绝；CI 架构测试防止有拨号点绕过。
5. **补齐**：egress 服务每 15s 扫描 `created_at ≥ T0` 的 openai/oauth 账号。首次观测套餐为 pro/prolite、且主出口是本号 v1 槽的账号：
   - 锁内原子预留：intent → 一次写 history → 一次写 extras；
   - 锁外验证，然后提交并读回；
   - 不足时记为 degraded，容量恢复后按 FIFO 补到目标；
   - 导入、分组、并发、权重、启用全部保持原流程。
6. **上线**：R1 生命周期工具 → R2 扩池 → R3 RS 蓝绿（写开关关）→ R4 观察模式 → R5 开写（T0）→ R6 金丝雀 → R7 常态。回退按逆序：关写（可选关路由）→ 停服务 → RS 热回退或冷回退（兼容版 = 05c1cf0d3 + 同字节 0068）。

## 1. S1–S8 评估
| 提案 | 结论 | 理由与证据 |
|---|---|---|
| S1 附加出口不是已保存代理 | 采纳，改 4 处 | ①不建外键：`CREATE TABLE … REFERENCES` 会对热表取 SHARE ROW EXCLUSIVE 锁 [I PG 语义]。账号 ID 为 `Uuid::now_v7`、不复用（`providers/openai/src/credential/oauth.rs:573`），删号后保留的成员行就是永久归属记录，`unique(host,port)` 防止跨号复用。②列拆为 host/port，库内 CHECK 端口段。③成员不可变，无 enabled 列。④不在投影中放哨兵：投影会被 `credential/admin.rs:682` 导出，再导入就会持久化；改用拨号访问器（§4b） |
| S2 异步只增补齐 | 采纳，改 3 处 | ①候选改用 RS 专用的轻量只读接口（管理列表曾达 2.3s 级 [I 运维记录]）。②T0 = RS `activated_at`，提交时 RS 复核 `created_at ≥ T0`，存量账号在库层被挡住。③允许部分预留，degraded 按 FIFO 补到目标；服务从不改启用状态。论证见 §1.1 |
| S3 提交锁序 | 采纳，补 2 处 | ①先无锁查回执，取锁后再查一次。②设置变更同样先 bump，与提交串行。无环依据：现有管理写一律先 bump（`gateway-store/src/postgres/provider_accounts/repository.rs:536,627,679`、`postgres/proxies.rs:474,800,906`），删号不取该锁（`repository.rs:434-446`）。事务内 `lock_timeout 2s`、`statement_timeout 5s` |
| S4 Live 走主出口 | 采纳 | Live 三处（`providers/openai/src/provider/live.rs:369,721,766`）已经经 `for_account` 走主出口，零改动；插件上游适配器（`provider/upstream_adapter.rs:111`）同样只走主出口 |
| S5 请求钉住不改 coordinator | 采纳 | request_id 每次 attempt 都透传（`gateway-core/src/engine/coordinator.rs:1197`）；截止时间可读（`engine/mod.rs:1004`）；同请求重选前先等旧租约释放（`provider_ports/lease.rs:157`）；Unreachable 只在拨代理 TCP 时标记（`transport/websocket/handshake.rs:303-304`、`provider/failure.rs:1186-1191`），此时必为 NotSent。规则见 §4c |
| S6 分配原子性 | 采纳 | 自有锁入口，不调用 v1 的 `remember/bind/provision`：`remember` 每次都整写 history（`allocator/native_allocator.py:28-49`），`provision` 可能 `ip addr add`（`:98-104`）。加 st_dev/st_ino 校验与占锁预算，integrity 与瞬态故障分开处理 |
| S7 扩池/退役互认 | 采纳，改 1 处 | 两段发布：注入后先发布健康三件套，验证通过后才发布可分配清单。intent 双向互斥。补槽端口改为 26900–26999，并排除已监听端口 |
| S8 单写者 | 采纳 | 适配器、插件零改动；egress 服务在 RS 新实例接管、旧实例退役之后才启动；兼容版作冷回退 |

### 1.1 S2 专项论证
**候选数据源**：RS `GET egress/accounts` 返回 provider/auth/plan_type/created_at/主出口/成员；v1 的 registry/history/slot-ledger 在锁内读取。firstPlan 取首个非空 `plan_type` 观测，持久化并记录观测延迟。T0 取首次开写时 RS 写入的 `activated_at`，之后不可改。范围只含 openai/oauth 的 pro/prolite。

**竞态**：
1. 账号已建但 v1 未 bind → `waiting_primary`，30 分钟内逐轮重试，超时转 `not_applicable`。
2. 扫描后主出口被换 → 提交 CAS（主代理 id + 规范 URL 摘要）返回 409 → 下一轮重评；已预留的槽仍属本号，复用而不新耗。
3. 账号被删 → 提交返回 404 → `not_applicable`；已预留的 IPv6 永久归属该号。
4. 插件或管理端同时写账号 → bump 锁与账号行锁串行；提交不改账号列。
5. 首次补齐按 firstPlan；补到目标要求当前套餐仍等于 firstPlan。
6. 服务停机期间 Free 升级为 Pro 的号会被纳入，窗口等于停机时长（见 §12）。

**已启用、正在服务的账号加成员**：提交不改账号列，因此 UpstreamConnection 不变，在途的额度、状态、Cookie CAS 不会伪冲突。运行时经 config revision（5s 对账 + Redis 通知）拿到新成员。在途租约保持原出口，续接按连接归属回到原出口（§4e）。总并发、权重、分组都不变。

**与其他流程互不干扰**：
- 插件：读 RS 账号用的是 `serde_json::Value`，`deny_unknown_fields` 只用在插件自身请求体上（plugin `main.rs:546-569`、`enablement.rs:17`），configRevision 只检查是否存在（`native.rs:60`）。它读回比对的启用、凭据版本、分组、并发、权重、主出口都不变。
- 适配器：只按已保存代理计数（`adapter/service/native_core/legacy_policy.py:209-214,328,519-525`），成员不在 `outbound_proxies` 中。
- M9 收尾与启用不变；补号器不必等待补齐。
- 重授权：不改 created_at，也不写主出口列。写主出口列的只有 `repository.rs:822,1010` 与 `proxies.rs:480,859,927`。
- 显式重导会替换主出口（`broker/fleet_slots.py:141-156`），成员仍属本号。

**degraded 补到目标**：每轮附加池 free>0 时按 created_at FIFO 处理。前提：账号存在、当前套餐等于 firstPlan、主出口仍是本号 v1 槽。缺口 = target−1 − 已提交成员 − 在途预留。只增不删；每号累计替补 dead 槽不超过 2 个。

## 2. Sol R2 / R1 逐条处置
| 编号 | v3 处置 |
|---|---|
| NB1 锁反序 | **消除**：无触发器、无外键，迁移不锁现有表。提交与设置变更都先 bump；删号和运行时 CAS 都不取 bump 锁，所以无环。等待由事务超时封顶，PoC-B 采样 `pg_locks` 与 p99 |
| NB2 主出口约束 | **结构消除**：成员不在 `outbound_proxies`，现有写路径改不到，代理的逐条删除及其部分成功语义也不受影响。首次提交在锁内校验主代理 id、规范 URL 摘要、代理行启用且 URL 一致、无他号共用该代理 id 或端点，且新成员端点不等于任何代理行（含已禁用）或任何账号 URL。普通路径换主或共用主出口不拦截（§12），成员仍属本号；主出口不可用时按 §4b 失效关闭 |
| NB3 开关/CAS/启用/审计 | **消除**：提交从不启停账号；回执优先返回；开关只拦新增；设置变更经 bump 与提交串行；CAS = 主代理 id + URL 摘要 + 现有成员；每次提交写审计 `account.egress.commit`（主体 AdminApiKey，`gateway-api/src/admin/auth.rs:87-106`） |
| NB4 M9 调度与恢复 | **消除**：与导入解耦，自驱对账；每号一个持久 job；启动时自动回收 intent 并用回执对账。管理密钥在启动或遇到 401 时从 `runtime_settings` 读取（与退役工具同法，`lifecycle/proxy_retirement_host.py:93-99`），可轮换，只存内存，客户端只开放限定接口。启用不再顺延 |
| NB5 重试预算 | **消除**：不新增决策，SameAccountConnectionRetry/ConnectionRotation 原样保留（`coordinator.rs:1771-1826,2087-2093`），仅在同号恢复时拨另一个未失败成员。prepare 失败与 stream 失败共用同一 planner 状态 |
| NB6 Live | **消除**（S4） |
| NB7 原子性/扩池 | **解决**（§6c、§7）：intent → 一次写 history → 一次写 extras；占锁 ≤2s；扩池的网络与 DAD 都在锁外；扩池与退役互认 intent；清单或归属错误转 integrity，连接错误重试 |
| NB8 蓝绿写入归属 | **消除**：适配器、插件不发版；唯一新写者在 RS 切换并退役旧实例后才启动；systemd + 状态目录 flock 保证单实例；各阶段的唯一写者见 §10 |
| Major 续接代价 | 一次池锁扫描，按（账号, response_id）取得 egress_key，再用纯函数映射到成员；选定后才建 client（§4e） |
| Major 插件 180s / Nit flock | 前者不适用（插件零改动）；后者见 §9：BreezeHost 隔离临时目录 + 合成夹具，不连生产账本 |
| Major 负载证据 | 水合缺列直接报错，不退化；planner 状态有界；PoC 记录连接数、后台写与 p99 |
| R1 条目 | B1→§4e；B2→§4c；M-1→§4a-b；M-2→§4d；M-3/M-4→§6c；M-7→§7；N-1→§9；B5→§5；B7→§10；B6/M-5/M-6 因插件与适配器零改动而不再适用 |

## 3. 迁移 `backend/migrations/0068_account_egress_members.sql`（加法、单事务、幂等）
```sql
set local lock_timeout = '3s';  -- 只建新对象，不触碰现有表
create table if not exists provider_account_egress_members (
  account_id text not null,                       -- 无外键：删号后保留为永久归属记录
  position   smallint not null check (position between 1 and 31),
  host       text not null check (host = '127.0.0.1'),
  port       integer not null check (port between 30000 and 32767),
  proxy_url  text not null check (char_length(proxy_url) between 16 and 512),  -- 含认证，保密级别同 outbound_proxies.proxy_url
  created_at timestamptz not null default now(),
  primary key (account_id, position), unique (host, port));
create table if not exists provider_account_egress_commits (
  idempotency_key text primary key check (char_length(idempotency_key) between 8 and 160),
  account_id text not null, request_sha256 text not null check (char_length(request_sha256) = 64),
  result_json jsonb not null, created_at timestamptz not null default now());
create table if not exists provider_account_egress_settings (
  id smallint primary key check (id = 1),
  group_writes_enabled boolean not null default false, routing_enabled boolean not null default true,
  activated_at timestamptz,                         -- 首次开写时写入，之后不可改（应用层保证）
  revision bigint not null default 1 check (revision > 0), updated_at timestamptz not null default now());
insert into provider_account_egress_settings(id) values (1) on conflict do nothing;
```
- `.frozen-sha256` 只追加一行（LF）。兼容分支 `compat/egress-0068` 只含同字节的 0068 和这一行。
- 05c1cf0d3 运行中不受影响（只在启动时校验，`gateway-store/src/postgres/connection.rs:15`），冷启动会拒绝。
- 永不删除 `_sqlx_migrations` 中的行。

## 4. RS 运行时
### 4a 模型与必读水合（M-1）
- 新文件 `gateway-core/src/account/egress.rs`：`EgressMember{position, proxy: OutboundProxy (maxWs=0), endpoint: ProxyEndpoint}`（Debug 不含 URL）、`EgressGroup{declared, members: Arc<[EgressMember]>}`。
- `ProviderAccount` 新增 `with_egress`（默认空）、`egress()`、`egress_blocked() = declared && outbound_proxy().is_none()`。`outbound_proxy()` 及“按代理启用过滤”的语义不变（`gateway-store/src/postgres/provider_accounts/rows.rs:438-442`）。
- 8 处构造账号的 SELECT 统一追加同一片段：`rows.rs:338,349,361`、`repository.rs:121,219,1309`、`admin_queries.rs:123`、`account_groups.rs:292` 所用查询。
  ```sql
  coalesce((select jsonb_agg(jsonb_build_array(m.position, m.proxy_url) order by m.position)
            from provider_account_egress_members m where m.account_id = <alias>.id), '[]') as egress_members,
  (select routing_enabled from provider_account_egress_settings where id = 1) as egress_routing
  ```
- `account_summary_from_row`（`rows.rs:473`）必须读这两列，缺列即报错，不退化。
- `declared` 只看是否存在成员行。`routing_enabled=false` 时 members 置空、`declared` 保留，账号回到仅主出口，阻断规则照常生效。
- 管理模型 `AccountRecord`（`gateway-admin/src/model/accounts.rs:175-182`）经 `mapping.rs` 填入 `egress_declared` 和 `egress_endpoints`。`effective_outbound_proxy()` 不变，所以 peer_link 的连接身份（`use_case/peer_link/upstream/accounts.rs:12-18`）与核心模型一致。

### 4b 永不直连（有组账号）
- `gateway-core/src/account/proxy.rs` 新增 `OutboundProxy::blocked()`：URL 为 `http://egress-blocked.invalid:9/`，带标志位，提供 `is_blocked()`。`gateway-egress/src/lib.rs:68-72,93-99` 遇到 blocked 返回 `InvalidOutboundProxy`。
- provider-openai 新增 `credential::egress::dial_proxy(account)`：被阻断时返回 `Some(blocked)`，否则返回 `outbound_proxy()`。拨号取值一律改走它：
  - `transport/client/backend.rs:911-928`（`for_account`，覆盖目录、usage、reset-credit、profile、Live、warmup）；
  - `credential/refresh.rs:66`、`credential/admin.rs:984`、`credential/profile_statistics.rs:308-311`；
  - `credential/oauth.rs:543-545`（重授权分支）、`provider/live.rs:721`、`provider/upstream_adapter.rs:111`。
- 哨兵只在拨号时产生，从不进入模型，所以不会被持久化或导出。
- 新增架构测试 `providers/openai/tests/credential/egress_dial_sites.rs`：按文件冻结 `src/**` 中 `.outbound_proxy()` 的出现次数并登记用途，新增出现即失败。允许的非拨号用途：`refresh.rs:59,77`（比较）、`credential/admin.rs:682`（导出）与 `:884`（存在性检查）、`admin/credentials.rs:43`（新建账号的显式代理）、`selector.rs:1227,1436`（无组账号排除比较）。
- 选号（`credential/selector.rs:1222-1230,1432-1437`）额外排除 `egress_blocked()` 的账号。
- 插件回调 `gateway-plugin/runtime/src/callback/accounts.rs:69-93`：有组且主出口不可用时返回 Conflict，不返回 None。
- 提交只接受 openai/oauth，其他 provider 不会有成员。

### 4c 同请求钉住（S5，B2）
- planner 维护 `pins: (request_id, account_id) → {endpoint, attempts_total, attempts_unreachable, failed, expires_at = context.deadline()}`。
- 每次选择时 `attempts_total += 1`；失败映射同步得到“本出口 Unreachable”时，`attempts_unreachable += 1` 并把端点记入 failed。不依赖租约释放时序。
- 已有钉住时：
  - 钉住端点不在 failed → 沿用；
  - 在 failed，且 `attempts_total == attempts_unreachable`（每次都证实未发出）→ 从 eligible−failed 中重选并改钉；
  - 否则返回 NotSent 的 `ProviderInfrastructureUnavailable`（诊断 `egress_pinned_unavailable`），不拨号。
- 由此，只要某次 attempt 可能已经发出，该请求在该账号上就永久锁定原出口，不会跨出口重放。
- 失败归因：`provider/failure.rs:833` 的第三参数改为本次实际出口 `EgressUse<'_>`（租约分配或维护路径的固定出口），`:850,1093` 据此判定并上报；8 个调用点同步修改。
- 钉住按截止时间清扫；全局上限 100 万条，超限后退化为按 `hash(request_id)` 确定性选择（仍是同请求同成员）。coordinator 的 `excluded_proxy_endpoints` 照旧生效，逐成员调用 `excludes_proxy`（`engine/mod.rs:1030-1038`）。

### 4d Planner（M-2，新文件 `providers/openai/src/credential/egress.rs`）
- 池 = 未阻断的主出口 + 按 position 排序的成员。无组账号不进入 planner，路径和各类键逐字节不变。
- 共 64 个分片锁。一次持锁内完成：查钉住/续接/粘滞 → 选最少在途 → in-flight+1 → 写粘滞与钉住。同一粘滞键并发冷启动只会绑定一个成员。
- 粘滞键取下游 WS 连接 id，没有时用既有会话亲和的 persistence hash（`provider/mod.rs:1303-1306`、`execution.rs:378-380`）。
- 选择顺序（冻结）：钉住 → 续接归属（§4e）→ 粘滞（未冷却、未排除）→ 最少在途（平局按游标轮转）。结果按实际出口写回粘滞和钉住。
- 冷却：只统计本出口的 Unreachable，时长 30s×2^(n−1)，上限 600s，带 epoch；成功时只有 epoch 未变才清零。冷却只限制新拨号。
- eligible 为空时选号层排除该账号；若发生竞态，返回 NotSent（`egress_pool_unavailable`）。
- `EgressAssignment` 以 `OnceLock` 字段放进 `CodexCredentialLease`（`selector.rs:2378-2391`），随租约 Drop 释放 in-flight，覆盖准备失败、取消、重试交接和流结束。选定出口后，经新增的 `CodexClient::for_account_egress(account, &assignment)` 建 client；分配到主出口时，各类键与 `for_account` 逐字节相同。
- 回收：状态按端点建键；快照中已消失的端点在 in-flight=0 时删除，条目数不超过池大小（≤32）。账号空闲 30 分钟、无在途、无钉住时整项删除。粘滞每账号 LRU 上限 4096，空闲 30 分钟过期。

### 4e 精确续接定位（B1）
- 仅当 `transport/protocol/responses.rs:220` 的 `transport_requirement(request)` 判定为 `ExactWebSocketContinuation` 时定位；该函数与 transport 共用。
- 新增 `CodexWebSocketPool::continuation_owner(account_id, response_id) -> Option<(egress_key, Live|Lost)>`。它在一次池锁内，沿用 `acquire` 的同一遍历（`transport/websocket/pool/mod.rs:182-196`），按 `key.account_id==account && slot.latest_response_id()==response_id` 放宽匹配，并按 response_id 查 tombstone。只读：不获取连接，也不建 client。严格的 `same_logical_connection` 复核仍留给 `acquire`（`pool/state.rs:150-159`）。
- 新增纯函数 `transport::client::account_egress_key(account, proxy)`，`for_account*` 也改用它（`backend.rs:109-120,912-921`），保证与拨号共用同一输入。planner 逐成员计算后与 egress_key 比对，即得成员。
- 结果为 Live 或 Lost 时选该成员，无视冷却；之后 `acquire` 按原逻辑复核逻辑连接与 `latest_response_id`，Lost 仍报 `ContinuationLost`。
- 未找到时按普通顺序选择，`acquire` 照旧走 NotFound、HistoryUnavailable 或客户端完整重放。跨下游连接接手（`pool/mod.rs:253`）不受影响。

### 4f 路径表
| 路径 | 出口 |
|---|---|
| Responses（`provider/mod.rs:1285-1289`）、Images/Search/JSON（`execution.rs:349-370`）、Messages（`messages/mod.rs:120`） | planner 选出的成员（含主出口） |
| refresh、usage、reset-credit、目录、warmup、profile/头像、OAuth、管理测试、Live、插件上游适配器、插件回调 | `dial_proxy`，只用主出口 |
| CAS 写回（`credential/repository.rs:282,303,383,455`、`gateway-store/.../core_adapter.rs:585-598`） | 租约中的原账号快照 |

WS 名额按成员 URL 计，成员 maxWs=0（`transport/websocket/pool/capacity.rs:19,67,83`）。请求位置取主出口的位置。trace 记录 `egress.selected{position}`，不含 URL。

## 5. Admin API（gateway-api → gateway-admin 用例 → 端口 → gateway-store）
通用约定：只用 GET/POST 和静态路径（`gateway-api/tests/architecture.rs:26`）；在 `admin/accounts/handlers.rs:14-15` 合并路由；鉴权与现有管理接口相同（会话或 `x-api-key`）；请求体 ≤64KiB，`deny_unknown_fields`；新模块全部私有，不改公开模块面（`apps/gateway/tests/architecture.rs:715`）。

**`GET /api/admin/accounts/egress/accounts`**
- 参数：`?createdSince=RFC3339&afterId=&limit≤200`，或 `?accountId=`；只返回 openai+oauth，键集分页。
- 返回 `{items:[{accountId, planType, createdAt, enabled, credentialRevision, outboundProxyId, outboundProxyEndpoint, primaryUsable, primaryUrlSha256, members:[{position, endpoint, urlSha256, createdAt}]}], nextAfterId, activatedAt, groupWritesEnabled, routingEnabled}`。`urlSha256` 按库中存储的规范 URL 计算。

**`POST /api/admin/accounts/egress/commit`**
- 请求体：`{accountId, idempotencyKey, expected:{outboundProxyId, primaryUrlSha256, members:[{position, endpoint}]}, add:[{position, proxyUrl}]}`。
- 约束：`add` 1–30 项，position 从现有最大值起连续；`proxyUrl` 必须是规范形式 `http://<user>:<pass>@127.0.0.1:<port>/`（`OutboundProxy::parse(u).expose_url()==u`），端口 30000–32767。
- 处理顺序：
  1. 无锁查回执：摘要相同 → 200 `replayed:true`；摘要不同 → 409 `egress_idempotency_conflict`；
  2. 设事务超时 → bump → 账号行 `FOR UPDATE` → 再查一次回执；
  3. 写开关关闭 → 409 `egress_writes_disabled`；
  4. 账号不是 openai/oauth → 409 `egress_unsupported_account`；账号不存在 → 404 `account_not_found`；
  5. `created_at < activated_at` → 409 `egress_account_predates_activation`；
  6. 主出口 CAS（id 与 URL 摘要相同、代理行启用且 URL 一致、无他号共用同一代理 id 或端点），不过 → 409 `egress_primary_changed|egress_primary_unavailable`；
  7. 现有成员按序比对不一致 → 409 `egress_group_changed`；
  8. 新端点等于主出口、任何代理行（含已禁用）或任何账号 URL 的端点 → 409 `egress_endpoint_conflict`；成员超过 31 → 409 `egress_group_full`；
  9. 插入成员（唯一冲突同样映射为 `egress_endpoint_conflict`），写回执与审计，提交。
- 不改 `provider_accounts`、凭据版本、额度或状态。
- 响应：200 `{accountId, idempotencyKey, replayed, configRevision, members:[{position, endpoint, urlSha256}]}`；422 `egress_invalid_request|egress_url_not_canonical`；503 `egress_lock_timeout`（已回滚，用同一幂等键重试）。

**其余接口**
- `GET /api/admin/accounts/egress/commit?idempotencyKey=` → 200 回执，或 404 `egress_commit_not_found`。
- `GET/POST /api/admin/accounts/egress/settings`：POST 体为 `{expectedRevision, groupWritesEnabled?, routingEnabled?}`。处理：bump → `FOR UPDATE` → CAS（不符返回 409 `egress_settings_revision_conflict`）→ 首次开写时写入 `activated_at` → 审计。响应 `{groupWritesEnabled, routingEnabled, activatedAt, revision}`。
- 账号列表项与详情新增只读字段 `outboundEgressEndpoints:[..]`、`egressPrimaryBlocked`。导出、导入、update、batch-update 均不涉及成员；前端本期不改。

## 6. egress 服务（MGMT 新进程，唯一写者）
### 6a 进程与身份
- 单元 `rs-egress-manager.service`：`ExecStart=/usr/bin/python3 -I /opt/rs-egress-20261206/egress/egress_service.py --config …/config.json`；`After=docker.service service-migration-rs-slots.service`，不设 `Requires`，也没有单元依赖它；`Restart=on-failure`、`UMask=0077`、`MemoryMax=512M`；不设 CPU 配额，以免拉长占锁时间。
- 单实例：flock `state/service.lock`。
- 启动校验：broker 单元的 `--private`/`--legacy-site` 参数（同退役工具的 authority 检查，`proxy_retirement_host.py:59-80`），以及适配器 `site.json` 中的 RS 站点名。
- RS 访问走逻辑入口 `127.0.0.1:28142`（经 nft 新连接路由到现役 RS，R0 核对）。若 `egress/settings` 返回 404（例如已回退到兼容版）则暂停，不写入。
- 管理密钥在启动或遇到 401 时，经 `docker exec prep-primary-pg-rs psql` 只读读取 `runtime_settings.admin_api_key`；只存内存，不落盘、不写日志。客户端只开放 4 个接口：accounts、commit、receipt、settings。

### 6b 文件契约（`management/private/`，写入均持 `registry.lock`）
- `egress-slots.json`：附加清单，字段同主清单（host/port/listener_port/username/password/ipv6/family/service）。要求 `port == listener_port ∈ [30000, 32767]`，各字段唯一且与主清单 `slots.json` 不相交，IPv6 属于 `2607:ff68:7:78::/64` 且不在 `retired-ipv6.json` 中。
- `egress-extras.json`：只记归属，`{schema:1, entries:[{account_id, site, ordinal, port, ipv6, created_at}]}`。
- `egress-intent.json`：`{account_id, site, slots:[{ordinal, port, ipv6}], created_at}`。
- history 条目：`{account_id, reservation_hash = sha256("egress:<site>:<acct>:<ordinal>"), retired:false, first_seen}`。
- 私有状态：`/opt/rs-egress-20261206/state/{observations.json, jobs/<acct>.json}`。

### 6c 锁与预留（S6；M-3/M-4/NB7）
- **加锁**：`open('registry.lock','a')`，`LOCK_EX|LOCK_NB` 每 50ms 轮询，最多 10s，超时本轮跳过。拿到锁后比对 `fstat(fd)` 与 `stat(path)` 的 (st_dev, st_ino)，不一致则释放并告警 `lock_file_replaced`。
- **临界区只做文件 I/O**：
  1. 处理残留 intent（§6e）；
  2. 重读 registry/reservations/history/retired/ledger/两份清单/extras；
  3. 校验主出口对本站可见：registry 中有 `port==主出口端口 且 account_id==acct` 的行；history 中该 IPv6 归属本号且未退役；ledger 的 site 等于 RS 站点，或无记录且 RS 站点就是 legacy 站点（同 `fleet_slots.py:62-64`）；RS 返回 `primaryUsable=true`，且 `primaryUrlSha256` 等于该行规范 URL 的 sha256；
  4. 缺口 = need − 本号未 dead 的 extras；
  5. 候选 = egress 清单中端口不在 extras、IPv6 不在 history 的槽；
  6. 取 min(缺口, 候选数)，依次写 intent → 一次写 history → 一次写 extras → 删除 intent。
- **占锁预算** 2s，超限且尚未写盘则放弃本轮。
- **v1 零影响**：v1 只分配主清单 25000–26999 段，且排除 history 中已有的 IPv6（`native_allocator.py:60-74,89`），所以附加 IPv6 一经预留就对 v1 不可见。v1 的 `rows/lookup` 也看不到 extras（`native_allocator_base.py:49-73`）。退役工具用 `LOCK_NB`，拿不到锁只是延后（`proxy_retirement_host.py:82-91`）。
- **错误分类**：清单损坏、归属冲突、history 与 extras 不一致 → 服务级 `inventory_invalid` 或该号 job 转 `integrity`，停写并告警；锁忙、网络错误、RS 503 → 重试。

### 6d job 状态机（每号一个文件）
`waiting_primary → reserved → verified → committing → complete | degraded`，旁路状态 `not_applicable | integrity`。
- **验证**（锁外；单号并行 ≤4，全局 ≤8）：地址在 eno1 上且不处于 tentative/dadfailed；`ss -Hlnt sport = :port` 有监听；用该槽自身认证经 CONNECT 访问 `api6.ipify.org` 和 cloudflare trace，出口 IPv6 与清单一致（复刻 `native_allocator_base.py:89-103`）。失败按 1m/10m/1h 退避，3 次后标 dead：仍归属本号，但永不提交。
- **提交**：幂等键 `egress:<acct>:<batchNo>`，先落盘 `phase=sent` 再 POST。结果处理：
  - 200 → 读回；
  - 409 group_changed/primary_changed → 重读状态；RS 已含预期成员视为成功，否则下一轮重评，连续 5 次转 integrity；
  - 409 writes_disabled → 暂停；
  - 超时、5xx 或断连 → 查回执，200 视为成功，404 则用同键同体重发。
- **读回**：position、endpoint、urlSha256 必须等于各规范 URL 的 sha256，主出口不变。不符时自动调用 settings 关闭 routing 与 writes（全局回到仅主出口），告警等待人工。
- **结果**：成员数 = target−1 记为 complete；否则记为 degraded（`capacity_exhausted|probe_failed`），按 §1.1 补到目标。`topUp` 默认 true。服务从不启停账号，也从不删除成员。

### 6e 恢复与 6f 只读接口
- **启动恢复**（锁内）：intent 的 IPv6 全都不在 history → 丢弃（未耗用任何槽）；全部在且归属一致 → 补写 extras；只有部分在 → integrity。另做一致性检查：属于附加清单的 history 条目必须都出现在 extras 中。`phase=sent` 的 job 先查回执再继续。恢复由扫描驱动，不依赖外部触发。
- **只读接口** `127.0.0.1:19753`（仅回环）：
  - `GET /capacity` → `{mainFree, egressFree, egressTotal, egressOwned, pendingReservations}`，口径同 v1 分配规则，供补号器读取（A6）；
  - `GET /status` → `{t0, writesEnabled, routingEnabled, lastScanAt, jobs:{…}, deadSlots, alerts}`。

## 7. 扩池与退役（S7、M-7）
**扩池**（新文件 `pool/expand_pool.py`）：主池 +291（25003、26400、26405–26499、26706–26899），附加池 +1771（30000–31770），合计 2034+291+1771 = 4096。IPv6 在 /64 内随机取 64 位主机部分，排除 history、retired、三份清单、eno1 现有地址和 `::`/`::1`/`::2`。计划文件含认证，0600 存放于 `management/private/expansion-20261206.json`。每批 50 槽：
1. **锁内**：存在未提交的 `retirement-intent.json` 或 `retired:` 预留时中止；复核端口与 IPv6 仍空闲（含 `bound_ports`）；写入 `expansion-intent.json`（prepared）。
2. **锁外**：执行 `ip -6 addr add … preferred_lft 0 valid_lft forever`，等待 DAD，确认默认源地址未变；经 gost API 注入 inline-auth 服务（`replacement_service()` 结构，`lifecycle/proxy_retirement.py:117-121`），确认 ready。
3. **锁内**：一次性发布健康三件套（gost.json、`proxy-pool/slots.json`），保持 18080 三方计数一致（`lifecycle/service_health.py:117-138`）。不一致窗口约等于注入耗时。
4. **锁外**：逐槽用自身认证验证出口。
5. **锁内**：只把验证通过的槽发布到可分配清单（主 `slots.json` 或 `egress-slots.json`），批次标为 committed。失败槽撤回 gost 服务、地址和三件套记录；它们从未进入 history，不留痕。中断后按 intent 幂等续做。

**退役工具**（修改 `lifecycle/proxy_retirement.py` 与 `proxy_retirement_host.py`）：
- `load_state` 增加 egress 清单、extras、扩池 intent（缺失视为空；extras 存在而清单缺失时 Deferred）。
- `retire_once` 开头和两次持锁时，若存在未提交的扩池 intent，则 Deferred `expansion_in_progress`。
- `ensure_unreferenced` 增加 extras 检查，命中报 `egress_consumer`。
- `new_plan` 的补槽端口只取 26900–26999，并排除两份清单、egress 清单、ledger、扩池 intent 的端口，以及 `bound_ports()`（/proc/net 中的 tcp/udp 监听）。这修复了扩池后会选中 26401–26404 的隐患（`proxy_retirement.py:97-98`）。`used_ips` 并入 egress 清单、extras 和扩池 intent。
- `restore_firewall` 的 active 集合并入 extras 的 IPv6（`proxy_retirement_host.py:256`）；`consumer_witness` 并入列表项 `outboundEgressEndpoints` 的端口。
- 附加槽不在主清单中，无法被选为退役对象（`proxy_retirement.py:84-86`）；本期成员不可退役。

## 8. 零交集文件白名单
**RS**（`rs-source`，base `05c1cf0d3`；路径相对 `backend/`）
- **新增源码**：`migrations/0068_account_egress_members.sql`；`crates/{gateway-core/src/account/egress.rs, providers/openai/src/credential/egress.rs, gateway-store/src/postgres/provider_accounts/egress.rs, gateway-admin/src/use_case/egress.rs, gateway-api/src/admin/accounts/egress.rs}`。
- **新增测试**：`crates/{gateway-core/tests/account/egress.rs, gateway-egress/tests/blocked.rs, gateway-store/tests/postgres/egress_members.rs, gateway-admin/tests/use_case/egress.rs, gateway-api/tests/admin/accounts_egress.rs, gateway-plugin/runtime/tests/callback/egress_blocked.rs}`、`crates/providers/openai/tests/{credential/egress.rs, credential/egress_dial_sites.rs, transport/egress_continuation.rs}`，以及各 tests 目录的 mod 注册行。
- **修改**：
  - `migrations/.frozen-sha256`（只追加）；gateway-core `src/account/{mod.rs, model.rs, proxy.rs}`；gateway-egress `src/lib.rs`；
  - gateway-store `src/postgres/provider_accounts/{mod.rs, rows.rs, repository.rs, admin_queries.rs, admin_adapter.rs, mapping.rs}`、`src/postgres/account_groups.rs`；
  - gateway-admin `src/{model/accounts.rs, ports/store.rs, use_case/mod.rs}`；gateway-api `src/admin/accounts/{mod.rs, handlers.rs, wire.rs, presenter.rs}`；gateway-plugin runtime `src/callback/accounts.rs`；
  - provider-openai `src/credential/{mod.rs, selector.rs, refresh.rs, admin.rs, profile_statistics.rs, oauth.rs}`、`src/transport/client/{backend.rs, mod.rs}` [I mod 导出]、`src/transport/websocket/pool/{mod.rs, state.rs}`、`src/provider/{mod.rs, execution.rs, failure.rs, live.rs, upstream_adapter.rs, messages/mod.rs, messages/stream.rs}`；
  - 受签名影响的既有测试 [I，例如 `gateway-store/tests/postgres/proxies.rs`]。
- **兼容分支** `compat/egress-0068`：只允许同字节的 0068 和 `.frozen-sha256` 的追加行。
- **禁止**：coordinator 与 engine 其余文件、其他 provider、gateway-host、既有迁移、deploy/config、前端、新增依赖。

**MGMT**（`mgmt-source`，新分支，base `2ea12cf`）
- **新增**：`egress/{egress_service.py, egress_store.py, rs_client.py}`、`egress/tests/{test_egress_store.py, test_egress_service.py, test_egress_flock.py}`、`pool/{expand_pool.py, tests/test_expand_pool.py}`、`lifecycle/tests/test_retirement_egress.py`、`units/rs-egress-manager.service`。
- **修改**：`lifecycle/{proxy_retirement.py, proxy_retirement_host.py}`。
- **禁止**：`allocator/*`、`broker/*`、`adapter/*`（全部）、`lifecycle/service_health.py`、`pool/{auth.py, restore-addresses.py}`、既有 systemd 单元。

**插件与适配器：零改动**（插件保持 0.1.129；适配器保持 28140 和现有 Caddy 配置）。

## 9. 机检门禁（每条单独执行；主控复跑，并核对 `git diff --name-only <base>..<target>` ⊆ 白名单）
RS（在 `backend/` 下执行）：
```
cargo fmt --all -- --check
cargo test -p gateway-core --test main account::
cargo test -p gateway-egress --test blocked
cargo test -p gateway-store --test main postgres::          # 临时 PG，主版本 18，与生产一致
cargo test -p gateway-admin --test main use_case::
cargo test -p gateway-api --test main admin::
cargo test -p gateway-api --test architecture
cargo test -p provider-openai --test main credential::
cargo test -p provider-openai --test main provider::
cargo test -p provider-openai --test main transport::
cargo test -p gateway-plugin-runtime --test main callback::
cargo test -p codex-proxy-rs --test architecture
(cd migrations && sha256sum --check --strict .frozen-sha256)   # 另按 _quality.yml:78-99 校验“全部登记、相对 base 只增不改”
git diff --exit-code feat/openai-multi-egress compat/egress-0068 -- backend/migrations/0068_account_egress_members.sql
git diff --check；改动 crate 的 src/ 下 rg '#\[cfg\(test\)\]' 无结果
```
- compat 分支：跑同一组 fmt、`gateway-store postgres::` 和两个 architecture 测试，并构建 Linux 二进制。
- 两份交付都按原字节计算完整 SHA-256，并在部署副本上复核。

MGMT（Python 3.13.5，与 BreezeHost `/usr/bin/python3` 一致）：
```
python3.13 -I -m py_compile <全部改动/新增 .py>
python3.13 -I -m unittest discover -s egress/tests -t .
python3.13 -I -m unittest discover -s pool/tests -t .
python3.13 -I -m unittest discover -s lifecycle/tests -t .
EGRESS_FLOCK_ROOT=<BreezeHost /tmp/egress-poc-<rand>> /usr/bin/python3 -I -m unittest egress.tests.test_egress_flock   # 合成夹具，不连生产分配器/gost/账本
sha256sum <交付文件原字节> → RECEIPT
```

## 10. 上线 R0–R7 与逆序回退
- **R0 只读预检**：核对 broker 的 `--private`/`--legacy-site` 与适配器 RS 站点名；28142 是否路由到 28206；26401–26404 的占用者，以及 26900–26999 和扩池端口是否被 nft/docker 占用；reclaimer 空闲、无未提交 intent、无 `retired:` 预留；PG 主版本。记录基线：gost 共 2034 个服务、各账本哈希、28206 健康、Caddy `@protected`。
- **R1 生命周期工具**：在 reclaimer 空闲时替换两个文件并重启它（它没有依赖者）。`--once` 应返回 idle，`--restore-firewall` 应为空操作。回退：恢复原文件。
- **R2 扩池**（§7）：终态为 4096 个槽，主池 free=325，附加池 free=1771，默认源地址不变，8080/18080 健康。回退：撤回尚未进入 history 的新槽。
- **R3 RS 蓝绿**：
  - 启动 `prod-rs-gateway-3610-egress`（28207），应用 0068（不锁现有表），写开关关闭。
  - 验收：无组账号的 egress_key、client 缓存键、WS 池键逐字节不变；Responses/Chat/Messages/WS/Live 冒烟通过；列表 `outboundEgressEndpoints:[]`。
  - 依次切换：nft 新表（priority −150，15 个入口）→ 28140 `gatewayPort` → 图片事件 LogPath → New API #44。
  - 28206 连续四次零连接，且后台任务与插件执行权租约都空闲后，SIGTERM 并移除，存档 inspect。
  - 兼容版与 PoC-B 的冷启动证据放在 `/opt/rs-gateway-3610-egress-*/compat/`。
- **R4 观察模式**：egress 服务在写开关关闭时只扫描、记录 firstPlan、提供 `/capacity`，不预留也不写入。`egressFree` 应为 1771。
- **R5 开写**：`POST settings {groupWritesEnabled:true}` 写入 `activated_at`（T0），此后创建的账号才会被纳入。
- **R6 金丝雀**：等下一次真实的 Pro/ProLite 导入，确认 job 为 complete、成员 9/4 且读回一致；原流程的分组、并发、权重、启用不变；各成员的 gost 服务与 `ss` 都有流量分布；无直连 OpenAI 443 [I 主机网络 conntrack 抽查]。
- **R7 常态**：监控 `/status` 的 degraded、integrity、deadSlots；补号器读取 `/capacity`。
- **回退（固定逆序）**：
  1. `POST settings {groupWritesEnabled:false}`：经 bump 与提交串行，返回时写入已切断。需要立即回到仅主出口时同时设 `routingEnabled:false`，约 5s 生效，无需部署。
  2. 停 egress 服务；job 与 intent 留存，重启后自动对账。
  3. RS：28206 仍在则热切回；否则以兼容版冷启动新容器 `prod-rs-gateway-3610-compat`（28208），按标准流程切 nft、28140、图片事件、#44。兼容版会忽略成员。
  4. 生命周期工具和扩池保留（向前兼容）。
  - 不删 `_sqlx_migrations` 行；成员行、回执、附加 IPv6 归属、监听与防火墙保护全部保留。
  - 唯一写者：R3 期间新旧 RS 都不写成员；R5 之后只有 egress 服务写；回退第 1 步之后无人写。

## 11. 上线前必验 PoC（可证伪）
**A 请求与连接归属**
- 环境：本机新 RS + 临时 PG/Redis + 假上游 + 4 个 CONNECT 代理 P0..P3（各绑不同回环源地址）+ 一个只有直连才可达的哨兵。
- 以下任一项不成立即否决：①200 并发屏障下，最少在途的分布差 ≤1；②同一粘滞键并发冷启动只绑定一个成员；③续接七种情形（Idle、Busy、Connecting、Lost、未找到、跨下游接手、冷却成员）与单出口基线一致；④停 P2：同号恢复改拨其他成员，`accountRotations` 不变，冷却期内 P2 出站为 0；⑤注入 Sent/Ambiguous 后再停钉住成员：跨出口出站为 0，报 `egress_pinned_unavailable`。
- 续：⑥禁用有组账号的主出口：refresh、usage、头像、OAuth、Live、插件 http_proxy 对哨兵的连接都为 0，且账号不可选；⑦无组账号逐字节不变；⑧关闭 routing 后 10s 内只走 P0；⑨Live 只经 P0。

**B 数据库与回退**（PG 18 临时实例 + 模拟写负载）
1. 应用 0068 期间，`provider_accounts` 在 `pg_locks` 中无新增等待，p99 不变；两会话交错（提交对删号、对改主出口、对开关切换、同一幂等键并发、锁超时 503 且无状态变化）中只有合法事务能提交，且无死锁。
2. 加成员后额度、状态、Cookie 的 CAS 全部成功，改主出口仍会冲突；8 处 SELECT 都返回成员，缺列时报错；测量 1 万合成账号下候选查询与水合的耗时。
3. 兼容版能在 0068 库上冷启动；05c1cf0d3 拒绝启动（符合预期）；兼容版到功能版在同一库上升级，迁移账本完整。

**C 分配与生命周期**（BreezeHost 隔离目录，真 flock，合成夹具）
1. 并行运行 v1 allocate（使用路径常量改指临时目录的副本）、egress 预留、退役发布、扩池批次；在四个点注入退出（intent 已写 history 未写、history 已写 extras 未写、扩池已注入未发布、退役 prepared 未发布），恢复后应复用原槽、IPv6 不多耗、一致性检查通过。
2. 跨站点不可见；占锁时间的 p99 与最大值都低于预算，reclaimer 只延后、不阻塞；篡改 history 或 extras 能被判为 integrity。

## 12. 需用户拍板事项与默认取舍
**需用户拍板：无。** A1–A3 已定；以下默认由主控确定，交付时向用户说明。

**默认取舍**：
1. 补齐在导入后异步进行：账号按原流程立即启用，附加出口通常 1 分钟内补上，满足 A4“不因附加不足保持暂停”。
2. 允许部分预留，容量恢复后自动补到目标。这覆盖 A4 末句“事后补齐 v1 不做”；如需只补一次，设 `topUp=false`。
3. 存量账号永不加组：由 `activated_at` 在库层强制，重授权与存量重导都不会触发。
4. 维护、OAuth、Live、插件上游适配器只走主出口；有组账号的主出口不可用时，整号停用直至人工恢复。
5. 普通管理路径更换或共享主出口不拦截（与现状一致）：成员仍属本号，审计会告警，并停止为该号补齐。
6. 成员不可变：dead 槽每号最多替补 2 个；已提交的成员本期不能退役或更换。
7. 读回不符时自动全局关闭 routing 和 writes，并告警。
8. 不改前端：通过 API 字段和 `/status` 查看状态。
9. 同号多 IP 的风控风险由用户接受；routing 开关可在秒级回到仅主出口。

**已知限制**：
- 无组账号的主出口被禁用或删除时会投影为直连（R18/R19）；回退到兼容版期间，有组账号也是如此，需另立修复。粘滞与钉住只存在内存中，蓝绿交接时会话可能换一次出口。
- 健康状态只计代理拨号失败，不计按 IP 的上游 403；HTTP client 缓存满 256 即全清（`backend.rs:103-105`），成员会加重这一现存抖动；egress 服务停机期间被升级为 Pro 的 Free 号会被纳入，窗口等于停机时长。

## 13. 用户确认的补充修订 A9：每出口按比例软上限（2026-12-06，覆盖 §4d 选择顺序第 3–4 步）
用户原话：“需要会话粘连，但是如果这个 ip 被新的会话请求沾满了呢？” → 选定“按比例软上限写进契约”。仅作用于有组账号；无组账号逐字节不变。
- 记号：`L` = 该账号调度器准入实际生效的并发上限（账号 `concurrency_limit`；为空时取与准入同源的默认/规则值）；生效上限未知或无上限时 `cap=∞`（软上限不生效）。`E` = 本次可用出口（未阻断的主出口 + 成员，去掉冷却中与本请求钉住表 `failed` 中的端点）；`N=|E|≥1`；`cap = ceil(L / N)`（冷却使 N 变小、cap 自动变大）。`inflight(m)` = planner 中该账号在出口 m 上的在途计数（§4d 同一计数）。
- 选择顺序（替换 §4d “粘滞 → 最少在途”，其余不变）：
  1. 钉住（§4c）→ 无视 cap（同请求不跨出口）。
  2. 续接归属（§4e）→ 无视 cap（上游协议硬约束，可短暂超过 cap）。
  3. 粘滞命中 s∈E：`inflight(s) < cap` → s；否则 `t = argmin inflight`（平局按游标轮转），若 `inflight(t) ≤ cap − 2`（滞回 2，防抖）→ 选 t 并把该粘滞键**改绑**到 t（会话迁移；原出口上进行中的续接与在途请求不受影响）；否则仍选 s。
  4. 无粘滞（新会话）：在 `inflight(m) < cap` 的出口中取在途最少（平局轮转）并写粘滞；若全部 ≥ cap（只在钉住/续接造成瞬时超额时出现），仍取在途最少。
- 不变量：软上限**永不拒绝、不排队**；准入仍只由账号并发上限决定（现有逻辑）。`N×cap ≥ L` ⇒ 全部出口达 cap 等价于账号已满（瞬时超额除外）。cap 计算、选择、`inflight+1`、粘滞写入/改绑在同一分片锁内原子完成。
- 可观测：trace `egress.selected{position, migrated}`（不含 URL）；`/status` 或诊断接口暴露各有组账号各出口的实时在途计数，供日后依据 `server_is_overloaded` 与单出口在途的相关性决定是否加每出口硬上限（不在本期）。
- PoC-A 追加（任一不成立即否决）：⑩L=100、5 个出口、78 个并发新会话 → 各出口在途 max−min ≤1；⑪单个重会话把所在出口推到 cap 后，其下一个新链请求迁到最空出口（差值 ≥2 时），其续接请求仍留原出口；⑫低于 L 时软上限不产生任何拒绝/排队。

## 14. 主控确认的交付说明
- §12 默认取舍 2（`topUp=true`，容量恢复后自动补到目标）作为本契约默认；它取代主控修订 A4 末句“事后补齐 v1 不做”。
- 契约来源：Opus v3（`C:\Users\10647\.claude\plans\t3-code-the-agent-glistening-crown.md`，363 行）+ 本节与 §13（主控按用户决定追加）。

## 15. Sol 终审 R3 修订（冻结；与 §0–§14 冲突时以本节为准）
来源：`REVIEW-PLAN-R3-sol.md`（6 Blocker / 7 Major / 1 Nit），经用户 2026-12-06 仲裁“冻结 v4、进入实现”采纳全部最小改法。

### 15.1 B1 永久归属不被普通写路径绕过
- RS 在**普通代理写入与账号指派的共同入口**（`gateway-store/src/postgres/proxies.rs` 新建/更新/`ensure_proxy_for_url`、`provider_accounts/repository.rs` 的导入 upsert 与 update 中解析 `AccountProxySelection::{Url,Saved}` 的路径）增加检查：代理 URL 规范化端点（host 规范化：`127.0.0.0/8`、`::1`、`localhost` 统一视为回环；端口）若等于 `provider_account_egress_members` 中任一端点，或为回环主机且端口 ∈ [30000, 32767] → 409 `egress_endpoint_reserved`，事务回滚。
- 水合、账号列表与统计从**存活账号**出发；已删账号的成员行只用于归属审计与容量统计（仍计为已归属）。
- `routingEnabled=false` 时仍保留持久成员投影（`declared`、端点）用于阻断与退役保护，只是不参与选路。
- egress 服务每轮复核有组账号主出口仍是本号的 v1 槽（registry+history）。主出口被合法换成本号另一个 v1 槽（显式重导）→ 重新基线；否则告警并停止该号补到目标（job→integrity），不影响已提交成员的路由。

### 15.2 B2 钉住以“传输层累计发送事实”为准
- `EgressAssignment` 携带 attempt 级累计发送标记（`Arc<AtomicBool>`，`mark_possibly_sent()` / `possibly_sent()`）。传输层在任何有效载荷可能写入上游时置位：WS 帧发送、HTTP 请求体开始发送，**包括同一 attempt 内 WS→HTTP 回落**（`transport/websocket/coordinator.rs:639`、`transport/client/stream.rs:674`）。
- 解除钉住（改钉其他出口）的唯一条件：本 attempt `possibly_sent()==false` 且失败为钉住端点的代理 TCP 拨号不可达。否则保持钉住；钉住出口不可用时：本 attempt 从未发送 → NotSent `egress_pinned_unavailable`；否则按既有错误交付，绝不跨出口重放。
- 钉住记录同样覆盖主出口：加组前已用主出口的同号请求保持主出口钉住。
- 活跃钉住不驱逐；钉住表上限 1,000,000，满表时有组账号的新请求在出站前返回容量错误 `egress_pin_capacity`；**删除 §4c 的 hash 兜底**。
- `routingEnabled=false` 后，需要继续使用已钉住附加出口的重试返回既有安全错误（不改走他出口）；已建立的传输自然结束。

### 15.3 B3 + M4：A9 修订（覆盖 §13 的迁移与滞回）
- **软迁移仅适用于无连接本地续接依赖的会话**：粘滞键为下游 WS 连接 id 的会话，一旦该下游连接在池中存在带 `latest_response_id` 的上游连接（新增定位器查询 `downstream_has_continuation_state(account_id, downstream_id)`），**不再迁移**；HTTP 会话（粘滞键为会话亲和 hash）与尚无续接状态的下游 WS 会话可按 §13 迁移。
- 续接查询按完整逻辑键匹配、仅去掉出口维度，并过滤过期 tombstone。精确 owner 与已发送钉住冲突、或 owner 已移出路由 → 沿用续接失败或客户端完整重放。只有已验证 owner 的续接可越过拨号冷却。
- 滞回 Δ：`cap ≥ 3` 时 Δ=2；`cap ≤ 2` 时 Δ=1（cap=1 即目标出口无在途才迁）。
- `(pool, L)` 取自 selector 成功拿租约时的并发池与上限（`selector.rs:761,1550` 的 `context.concurrency_limit(selected)`；Guardian Reserved 池独立计数）。planner 按 (pool, account, endpoint) 计数；在同一分片锁内过滤冷却、请求失败端点与 coordinator 排除端点后计算 cap、选择、递增、更新粘滞。
- 钉住/续接命中不把已迁移会话的粘滞写回旧出口。
- `N×cap ≥ L` 仅为单向蕴含（删去“等价”表述）。
- 测试必须覆盖插件 Pro（L=10、10 个出口、cap=1）的分布。

### 15.4 B4 + 用户仲裁“首次扫描到的套餐”
- 资格：`created_at ≥ T0` 且**T0 之后**的首次扫描观测到的非空 planType ∈ {pro, prolite}；记录观测延迟。R4 观察模式（T0 之前）的观测记录不作为资格依据。
- T0 在开写事务（bump 锁内）生成；迁移 0068 的设置表增加 `check (not group_writes_enabled or activated_at is not null)`。
- 提交 CAS 增加 `expected.planType`，锁内复核当前套餐与 firstPlan 一致，否则 409 `egress_plan_changed`。
- `waiting_primary` 超时只告警、不终态，晚绑定的主出口仍可复评。
- 用户已知并接受：导入后首个扫描周期内套餐恰好变化的极少数账号可能判错。

### 15.5 B5 + 用户仲裁“健康检查识别扩池批次”
- `lifecycle/service_health.py` 识别持久化的 `management/private/expansion-intent.json`（prepared/injected/published 阶段），只容许**精确等于该批次**的新增差异（服务名、addr、interface、inline auth、slots 行逐项匹配）存在于运行中 gost、gost.json、`proxy-pool/slots.json` 三方之间；其余服务仍严格逐项校验。该改动在 R1 随生命周期工具一起上线（先于扩池）。
- 扩池阶段只向前：向任一可分配清单（v1 或 egress）发布前先落盘阶段；一旦有槽可被分配器领取，不再按旧 intent 撤回该槽。
- PoC-C：在每次发布之间注入退出，并持续采样 8080/18080，要求零 503。

### 15.6 B6 + 用户仲裁“兼容回退版也带直连保护”
- 兼容分支 `compat/egress-0068`（base 05c1cf0d3）= 同字节 0068 + `.frozen-sha256` 追加行 + **最小守卫**：水合 `egress_declared`（存在成员行），有组且主出口投影为 None 的账号不可选、不可拨（与功能版相同的阻断点：`for_account`、`refresh`、gateway-egress 拒绝 blocked 哨兵）。不含其他功能代码。
- 首条成员提交（R5）之前，兼容版必须已构建并通过 0068 库冷启动与守卫测试。
- 切流：28140 启动时读入 `gatewayPort`，沿用既有“零连接时改 site.json 并重启 28140”规程，或经已验证的回环路由接管新连接；旧 RS 退役门禁覆盖导入收尾、SSE/WS、Live 通话与后台租约（不止四次零连接采样）。
- 回退顺序：关写 → 结清未决提交 → 逐实例读回 routing 修订 → 验证兼容版就绪 → 切流 → 自然排空。

### 15.7 Major / Nit 落实条件
- **M1**：提交事务锁账号行后只做 MVCC 代理读取（不锁代理行）；单语句 `lock_timeout`/`statement_timeout` 之外另设整事务上限并实测；GET、CAS、探测共享同一组 URL 规范化夹具（尾斜杠、百分号编码、认证大小写、旧 URL）；单测“同键并发重试且账号已删”时回执优先。
- **M2**：coordinator 零改动的前提是“只有既有策略决定再次选择同号时才重选成员”；分别规定固定账号、最后一个备选消失、opening 耗尽的终态；PoC 统计实际代理拨号、payload 发送、`accountRotations`，覆盖准备阶段失败。
- **M3**：管理密钥按退役工具先例（固定 SQL、专用 Docker socket、捕获输出、有界超时）读取，只存内存；遇 `40103` 重读一次仍失败则暂停；经 28142 访问须用同一新连接核实实际后端与功能路由、禁止重定向；未知路由/错误后端/`40103` → 暂停预留与提交；区分兼容版路由 404 与业务 404。
- **M5**：blocked 哨兵须在 HTTP client 缓存查找之前、WS 与受管拨号的目标解析（`for_destination`）之前被拒；保留 peer_link 对 OAuth 的排除回归；Live registry 记录建立通话时的主出口身份，sideband 与 hangup 复核；PoC 先预热默认与有代理 client，再禁用/删除主出口验证全部受管拨号路径。
- **M6**：锁文件同一绝对路径与 inode、永不替换；v1“registry 已写、reservation 未清”的同槽同归属重复视为可恢复；整个 ledger 缺失暂停分配，legacy 例外只适用于可信 ledger 中缺单条记录；egress、扩池、退役互认未发布阶段；探测后复验槽端口/IPv6/认证/站点/归属；提交前持久化 dead 槽、实际 POST 请求体、幂等键与批次；已确认提交后主出口被合法改换 → 单号重新对账；以实测验收 2s 占锁预算（含 fsync）。
- **M7**：白名单补充真实调用点（`credential/codec.rs`、`transport/websocket/coordinator.rs`、`transport/client/stream.rs`）、审计枚举（`gateway-admin/src/model/audit.rs`）、健康检查（`lifecycle/service_health.py`）与 API 文档（`docs/api.md`）；PG 集成测试不得跳过（`CI=1`，并核对实际执行用例数）；按仓库原生门禁加严格 Clippy（`docs/architecture.md:1624`：`cargo +1.99.1 clippy --manifest-path backend/Cargo.toml --all-targets --all-features --locked -- -D warnings`，至少对改动 crate）。
- **N1**：egress 服务的 systemd 入口用自带 sys.path 的引导脚本（`-I` 下不把脚本目录或 cwd 加入搜索路径）；门禁以真实 `ExecStart` 与相同隔离参数验证服务与 flock 用例可加载，并核对用例实际执行数。

## 16. 用户仲裁记录（2026-12-06）
1. 冻结 v4，直接进入多线程实现（代码阶段仍由 Opus 异构审查 + PoC 兜底）。
2. “导入时套餐”= T0 之后首次扫描观测到的套餐（§15.4）。
3. 扩池期间健康检查识别扩池批次（§15.5）。
4. 兼容回退版带直连保护（§15.6）。
5. 用户要求“把任务尽可能分多的线程执行”（§17）。

## 17. 冻结切片表（零交集白名单；路径相对各仓库）
共同约束：无组账号行为与各类键逐字节不变；不得新增依赖；改动 crate 的 `src/` 不得出现 `#[cfg(test)]`；tests 的 `mod` 注册行每切片只加自己的行；每切片独立 worktree / 分支 / `CARGO_TARGET_DIR`；交付必须 `git commit` 并回报 branch + SHA；主控机检 `git diff --name-only <base>..<sha>` ⊆ 白名单并复跑门禁。

**W1（立即并行）**
- **RS-TYPES**（rs-source，base=本契约提交）：gateway-core `src/account/{egress.rs(新),mod.rs,model.rs,proxy.rs}` + `tests/account/egress.rs`；gateway-egress `src/lib.rs` + `tests/blocked.rs`（blocked 在 client 构建与 `for_destination` 之前拒绝）；gateway-admin `src/model/accounts.rs`（`AccountRecord` 增 `egress_declared`、`egress_endpoints`）；provider-openai `src/credential/egress.rs(新)`（`dial_proxy`、`EgressHints`、`EgressAssignment`（含累计发送标记）、`EgressUse`、`EgressContinuationLocator` trait（`continuation_owner`、`downstream_has_continuation_state`）、`EgressPlanner` API 骨架：本切片对一切账号返回主出口）、`src/credential/mod.rs`、`src/credential/selector.rs`（仅 `CodexCredentialLease` 增 `egress` 字段与访问器）、`src/transport/client/{backend.rs,mod.rs}`（纯函数 `account_egress_key`、`CodexClient::for_account_egress`；`for_account` 的键逐字节不变）、`src/transport/websocket/pool/mod.rs`（为池实现 locator 的签名，返回“无”）。
- **M-SVC**（mgmt-source）：`egress/{__init__.py, egress_service.py, egress_store.py, rs_client.py, bootstrap.py}`、`egress/tests/{test_egress_store.py, test_egress_service.py, test_egress_flock.py}`、`units/rs-egress-manager.service`。
- **M-POOL**（mgmt-source）：`pool/{expand_pool.py, tests/test_expand_pool.py}`（只交付代码与夹具测试，不得执行真实扩池）。
- **M-LIFE**（mgmt-source）：`lifecycle/{proxy_retirement.py, proxy_retirement_host.py}`、`lifecycle/tests/test_retirement_egress.py`（保持原文件行尾）。
- **M-HEALTH**（mgmt-source）：`lifecycle/service_health.py`、`lifecycle/tests/test_service_health_expansion.py`（§15.5）。

**W2（RS-TYPES 交付并机检后并行，base=RS-TYPES 提交）**
- **RS-DATA**：`backend/migrations/0068_account_egress_members.sql(新)`、`.frozen-sha256`；gateway-store `src/postgres/provider_accounts/{egress.rs(新),mod.rs,rows.rs,repository.rs,admin_queries.rs,admin_adapter.rs,mapping.rs}`、`src/postgres/{account_groups.rs,proxies.rs}`；gateway-admin `src/{ports/store.rs,use_case/egress.rs(新),use_case/mod.rs,model/audit.rs}`；gateway-api `src/admin/accounts/{egress.rs(新),mod.rs,handlers.rs,wire.rs,presenter.rs}`；`docs/api.md`；tests `gateway-store/tests/postgres/egress_members.rs`、`gateway-admin/tests/use_case/egress.rs`、`gateway-api/tests/admin/accounts_egress.rs` 及受签名影响的既有测试。
- **RS-PLANNER**：provider-openai `src/credential/{egress.rs,selector.rs,mod.rs}`；gateway-plugin runtime `src/callback/accounts.rs` + `tests/callback/egress_blocked.rs`；tests `providers/openai/tests/credential/egress.rs`。
- **RS-TRANSPORT**：provider-openai `src/transport/websocket/{coordinator.rs,pool/mod.rs,pool/state.rs,pool/downstream.rs}`、`src/transport/client/stream.rs`、`src/provider/{mod.rs,execution.rs,failure.rs,live.rs,upstream_adapter.rs,messages/mod.rs,messages/stream.rs}`、`src/credential/{refresh.rs,admin.rs,profile_statistics.rs,oauth.rs,codec.rs}`；tests `providers/openai/tests/credential/egress_dial_sites.rs`、`providers/openai/tests/transport/egress_continuation.rs`。

**W3**：RS-COMPAT（`compat/egress-0068`，base 05c1cf0d3；0068 取自 RS-DATA 原字节 + §15.6 最小守卫）；主控按 types → data → planner → transport 集成并复跑全量门禁；Opus 按切片并行异构审查；PoC-A（`poc-a@9908cfa`，`--mode full`）/B/C 实跑。
