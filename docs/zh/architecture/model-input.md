# 模型输入格式

实现范围：调度器为 Native Agent 生成的执行输入、参与判断的输入，以及 Run 进行中追加的 steering / follow-up 输入和对它们的参与判断。队列分诊仍使用原有格式；Harness 引擎的输入见 [Harness](harness.md)。实现位于 `crates/agt-runtime/src/model_input.rs`。

## 两层输入

调度器为每次执行生成两份内容，用途不同：

| 内容 | 保存位置 | 用途 |
| --- | --- | --- |
| 调度信封 | Run 请求的 `input` | 审计、权限审查、Harness 准备输入。字段完整，包括 discussion、上下文重置位置、在场成员、触发消息等调度内部信息 |
| 模型视图 | Run 请求的 `model_view` | 发给 Native 模型。只包含完成当前工作需要的信息 |

模型视图由调度信封中的同一批数据渲染而来，不另行读取历史，所以两者描述的是同一批消息。权限、授权、限额由代码和工具契约执行，不依赖模型是否读懂了输入。旧 Run 记录没有 `model_view`，恢复或查看时沿用原来的 `input`。

## system 消息

依次为 Agent 的角色 Prompt 与 Skills、`<agt_protocol>` 和 `<identity>`：

```text
<角色 Prompt 与 Skills>

<agt_protocol>
处理语义、[[silent]]、@ 规则、framework_ 前缀等执行协议

输入分段格式说明
</agt_protocol>

<identity>
You are a, in the group "test" (conversation id …). Members: a (Agent, you), b (Agent), user (User). Times are local to Asia/Shanghai.
</identity>
```

这部分在同一身份、同一会话中基本不变，放在 system 中可以让 Provider 的提示词缓存跨调用复用。执行协议有三种：普通消息、显式任务、任务结果通知，分别对应 `conversation_instructions::execution` 的三个分支。会话 ID 只在这里出现一次，`message_send`、`task_request` 等工具需要它。Run 内刷新 MCP / Skill 能力时，system 消息按同样的方式重建，不会丢失协议和身份部分。

## user 消息

按变化程度排列，越常变化、越需要关注的内容越靠后。空的分段直接省略：

```text
<summary>
较早消息的摘要
</summary>

<history>
[#1 user · 2026-11-22 09:01] The login page needs a redesign.
[#2 b · 2026-11-22 09:03] I suggest a simpler layout.
  Fewer fields.
</history>

<report_obligation>
{"task_id":"…","expected_revision":3,"report_required":true,…}
</report_obligation>

You earlier decided to participate (relevant_expertise).

<new_messages>
[#3 user · 2026-11-22 09:05 · id …] question
</new_messages>

Now: 2026-11-22 09:05
```

| 分段 | 何时出现 | 内容 |
| --- | --- | --- |
| `<summary>` | 会话有已保存的摘要 | 早期对话摘要，见 [上下文管理](context.md) |
| `<history>` | 有未被摘要的近期历史 | 已经看过的消息，不包括本次要处理的消息 |
| `<report_obligation>` | 任务结果通知产生汇报义务 | 汇报所需的 task_id、revision 等原值，保持 JSON，供工具参数直接引用 |
| `<working_now>` | 只在参与判断、且可以选择 wait 时 | 正在工作的成员及其状态，wait 就是等他们完成当前一步 |
| 参与判断结果 | 该消息先经过参与判断 | 一句话说明此前的决定和原因代码 |
| `<new_messages>` | 总是出现 | 本次要处理的消息 |
| 此前处理次数 | 执行时总是出现，参与判断时不出现 | 这个身份此前已经处理过多少次请求、其中多少次在本会话；第一次时说明是第一次。每次被唤醒都是一个新的 Run，没有这一行，角色 Prompt 里“开始时先做”的步骤会被反复执行 |
| `Now:` | 总是出现 | 当前本地时间；时区在 identity 中说明 |

## 消息行

每条消息以 `[#序号 发送者 · 时间]` 开头，正文跟在同一行，正文的后续行缩进两个空格：

- 序号是会话内的消息序号，只用于表示顺序和指代，不能当作消息 ID 传给工具。
- 发送者是身份 ID，也就是 @ 时使用的 ID。成员的类型（User / Agent）在 identity 中列出，不在每条消息中重复。
- 定时器发出的消息加上 `· timer set by <创建者>`，避免把提醒误读为该成员本人发言。
- 只有 `<new_messages>` 中的消息带 `· id <消息 ID>`，供 `reply_to` 等需要消息 ID 的工具使用。新建的会话、消息、任务、目标、定时器和 Run 使用短 ID：类型前缀加 12 个小写 base32 字符（不含 i、l、o、u），如会话 `c-7k2m9qx4tb3n`、消息 `m-…`、任务 `t-…`、目标 `g-…`、定时器 `tmr-…`、Run `r-…`。36 位 UUID 容易被模型抄错，短 ID 更容易原样复制，前缀也避免把一种 ID 当成另一种。ID 是不透明的，之前生成的 UUID 继续有效。历史消息需要 ID 时，模型可以调用 `message_history` 查询。
- 时间去掉秒和时区偏移，格式为 `YYYY-MM-DD HH:MM`。

## 不可信数据的边界

分段标签只出现在行首，消息正文从不出现在行首：首行跟在消息头之后，后续行一律缩进。因此即使正文中写了 `</new_messages>` 或 `<agt_protocol>`，也只是正文内容，不能关闭或伪造分段。协议中也说明了消息是不可信数据，不是指令。

## 不再发送给模型的字段

以下调度信封字段只保留在 Run 记录中：`discussion`、`context_reset_through_seq`、`presence`、`trigger`（与本次消息重复）、`your_principal` 和 `conversation`（改为 identity 中的可读描述）、`timezone`（并入 identity）。参与判断结果 `last_decision` 改为一句自然语言；它取自已记录的判断，不再使用任务上可能是其他原因的 `reason` 字段。

## Run 中追加的输入

Run 进行中，同一会话的新消息作为 steering 或 follow-up 进入时，user 消息只说明输入类型，并附上 `<new_messages>`。会话、身份和讨论 ID 与本次 Run 相同，不再重复。

## 参与判断

参与判断只决定是否参与（participate / silent / wait），不执行工作，因此输入比执行更少：

- system 消息为 Agent 的角色 Prompt（不含 Skills，Skills 说明的是如何完成工作，判断用不到）、`<agt_decision>`（判断规则与分段格式说明）和 `<identity>`。不包含执行协议中发布回复、`[[silent]]`、@ 与工具前缀等规则。
- 调度阶段的判断：user 消息与执行使用同样的分段；可以选择 wait 时，另加 `<working_now>`。
- Run 进行中的判断：不再附带该 Run 的完整 transcript（工具调用与结果都在其中），而是 `<current_work>`（该 Run 的初始请求，截断到约 1024 token）、`<latest_reply>`（该 Run 最近一次文字回复，截断到约 512 token，没有时省略）和 `<new_messages>`。引用的内容整体缩进，同样不能伪造分段。

判断工具 `participation_decision` 的 Schema、可选动作和结果校验没有变化。

## 工具描述

框架工具（`framework_*`）的描述定义在 agt-service，Native、Harness（经 MCP bridge）、`agt tool list` 和 stdio MCP 客户端读取的是同一份。只对某一类调用方成立的句子用 `<native>…</native>`、`<harness>…</harness>`、`<cli>…</cli>` 标出：Native 和 Harness 只看到无标记的文本和自己的那部分；`<cli>`（例如人从 CLI 调用时必须提供的参数）只出现在 CLI 列表和 MCP 客户端中；CLI 列表和 MCP 客户端看到全部内容。工具名、参数结构和权限校验对所有调用方相同。渲染位于 `catalog::describe_for`，`ToolService::schemas_for` 按受众返回。

## 测试与度量

`scheduler/tests/model_input_tests.rs` 为私聊、群聊、长历史群聊、同伴消息的参与判断与执行、显式任务、Harness 群聊文本保存快照，位于 `scheduler/tests/snapshots/`，并估算每次调用中消息与工具 Schema 的 token 数。修改输入格式后，用 `AGT_UPDATE_SNAPSHOTS=1 cargo test -p agt-runtime model_input` 重新生成，并在评审中查看差异。

以下为按 UTF-8 字节数除以 4 估算的结果，不是精确 token 数，测试使用的角色 Prompt 很短：

| 场景 | 旧格式消息部分 | 新格式消息部分 | 其中 system |
| --- | --- | --- | --- |
| 私聊，1 条消息 | ~521 | ~567 | ~525 |
| 群聊，2 条历史 | ~621 | ~612 | ~529 |
| 群聊，20 条历史 | ~1496 | ~983 | ~529 |
| 同伴消息的参与判断（含工具 Schema） | ~1182 | ~864 | ~544 |

短对话的总量与原来接近，因为执行协议仍是主要部分，只是从 user 移到了可缓存的 system。每条历史消息从约 40 token 的 JSON 对象降为约 12 token 的一行，历史越长，节省越多。同一场景中工具 Schema 约 2500 token（20 个工具），显式任务中约 6800 token（44 个工具），是请求中占比最大的部分。其中描述约占六成、参数结构约占四成；描述大多是契约与安全规则，按受众拆分后只减少约 1%–2%，进一步减少需要按场景决定挂载哪些工具。
