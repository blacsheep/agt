# Harness

| Overview | |
| --- | --- |
| **What it is** | An external execution engine (Codex, Claude Code or DeepSeek Harness) and the project directory it works in |
| **CLI** | `agt harness` |
| **Agent tools** | `resource_*` with `kind: "harness"`, `harness_models`, `harness_session_*` |
| **Web console** | **Resources** → Harness; **External harness** in the agent form; `/model`, `/status` and other commands in conversations |
| **File** | `harnesses/<category>/<name>/harness.yaml` |
| **Crate** | `agt-harness` |

## What it does

A harness lets an agent run on an external coding agent instead of agt's own model loop: [Codex](https://github.com/openai/codex), [Claude Code](../guide/claude-code.md), [DeepSeek Harness](../guide/deepseek-harness.md) or another ACP agent. The harness brings file editing, shell commands and its own sandbox, so these agents can write and test code, including MCP servers for the rest of the team.

For Codex, agt starts `codex app-server`, keeps one Codex session per agent per conversation, forwards Codex's approval requests to the [approval queue](./permissions.md), and publishes Codex's final answer as the agent's reply. Codex uses its own login and configuration; agt stores no Codex credentials.

A harness can use [Claude Code](../guide/claude-code.md) instead (`"engine": "claude-code"`). agt runs it headless, one process per turn, offers agt's tools to it as an in-process MCP server, and sends its permission prompts to the same approval queue. [DeepSeek Harness](../guide/deepseek-harness.md) (`"engine": "deepseek-harness"`) is driven over the Agent Client Protocol, with agt's tools mounted as a loopback HTTP MCP server for each turn.

## How to use it

1. Install the engine and sign in as the user that runs agt; for Codex, run `codex login`.
2. Create the harness:

```bash
agt harness resource create toolsmith --file ./toolsmith.json
agt harness resource test toolsmith
agt harness models toolsmith
```

3. Create an agent on it: `agt agent create toolsmith --harness toolsmith --prompt toolsmith`.
4. Talk to it in a direct chat, or mention it in a group.

## Common parameters

| Parameter | Meaning |
| --- | --- |
| `working_directory` | The project the harness works in |
| `sandbox` | `read_only` or `workspace_write` |
| `model`, `reasoning_effort` | Defaults for new sessions |

## All parameters

### File: `harness.yaml` (JSON when created from the CLI)

```json
{
  "engine": "codex",
  "executable": "/usr/local/bin/codex",
  "working_directory": "/home/me/projects/tools",
  "sandbox": "workspace_write",
  "model": "gpt-5.5",
  "reasoning_effort": "medium",
  "timeout_seconds": 1800,
  "description": "Builds MCP servers for the team"
}
```

| Field | Required | Default | Meaning |
| --- | --- | --- | --- |
| `engine` | yes | | `codex`, `claude-code`, `deepseek-harness` or `acp` (another [ACP agent](../guide/deepseek-harness.md#other-acp-agents)) |
| `executable` | yes | | Absolute path of an existing Codex, Claude Code or `dsh` binary |
| `working_directory` | yes | | Absolute path of an existing directory |
| `sandbox` | yes | | `read_only` or `workspace_write` |
| `model` | no | Codex's default | Default model for new sessions |
| `reasoning_effort` | no | Codex's default | Default reasoning level for new sessions |
| `timeout_seconds` | no | `1800` | Time limit for one turn, 10 to 86400 |
| `description` | no | | At most 4096 bytes |
| `args` | no | | `acp` only: arguments that start the agent's ACP server |
| `auth_method` | no | | `acp` only: the ACP auth method to select when the agent needs sign-in |
| `inherit_mcp_servers` | no | `true` | `codex` only: `false` starts Codex with every MCP server in its own config files (`~/.codex/config.toml` and project config) disabled, so it offers only agt's tools and starts no extra server processes. Servers whose names use characters other than letters, digits, `_` and `-` stay on. |

Unknown fields are rejected.

### `agt harness resource`

| Command | Options | Meaning |
| --- | --- | --- |
| `create <name>` | `--file <json>` (full object), `--category <c>` | Create a harness |
| `update <name>` | `--file <json>` (fields to change), `--category <c>` | Update a harness |
| `test <ref>` | `--category <c>` | Check the configuration without running a model |
| `list`, `info`, `delete`, `category` | | See [Resources](./resources.md#shared-cli-commands) |

### Inspecting Codex

| Command | Meaning |
| --- | --- |
| `agt harness models <ref>` | Models and reasoning levels Codex reports for this harness |
| `agt harness skills <ref>` | Skills Codex finds in the project |
| `agt harness mcp <ref>` | MCP servers configured in Codex, and their status |
| `agt harness capabilities` | Which engine operations agt supports |

### `agt harness session`

Each agent has one session per conversation. Sessions keep the configuration they started with; changing the harness affects new sessions only.

| Command | Options | Meaning |
| --- | --- | --- |
| `list` | | All sessions |
| `current` | `--principal <agent>` `--conversation <id>` | Get or prepare the session for an agent in a conversation (does not start Codex) |
| `info <id>` | | Session details |
| `models <id>` | | Models available to this session |
| `skills <id>`, `mcp <id>` | | Skills and MCP servers seen by this session |
| `configure <id>` | `--model <m>` (required), `--effort <level>` | Change model and reasoning level for this session, from the next turn |
| `rename <id> <title>` | | Name the Codex thread |
| `compact <id>` | | Ask Codex to compact its context and wait (may call the model) |
| `cancel <id>` | | Stop the running turn. File changes already made remain. |

### Conversation commands

`/model`, `/status`, `/permissions`, `/compact`, `/rename`, `/skills`, `/mcp`, `/new`, `/stop`. See [Conversations](./web-console.md#message-box-commands).

### Agent tools

| Tool | Parameters | Meaning |
| --- | --- | --- |
| `harness_models` | `reference` | Models and reasoning levels of a harness |
| `harness_session_get` | `conversation`, `target` | The session of agent `target` in a conversation |
| `harness_session_models` | `conversation`, `target`, `session` | Choices for that session |
| `harness_session_configure` | `conversation`, `target`, `session`, `model`, `effort?` | Change that session's model and reasoning level |

These need `resource_management`. The caller and `target` must both be members of the conversation. Sessions that are running or need review reject changes.

### What harness agents support

| Supported | Not supported |
| --- | --- |
| Role prompt, skill index, and agt MCP resources (via AGT bridge) | Explicit delegate allowlists |
| `resource_management`, `task_collaboration`, messaging, memory, tasks | `local_execution` |
| Response policies `mentioned` and `manual` | Response policy `all` |
| Streaming preview, `/stop`, `/new` | `/review`, `/diff`, importing or forking Codex threads |

Which conversation commands each engine supports is listed on the [Codex](../guide/codex.md), [Claude Code](../guide/claude-code.md) and [DeepSeek Harness](../guide/deepseek-harness.md) pages.

## Related modules

- [Agent](./agent.md): choosing a harness instead of a model
- [Permissions](./permissions.md#all-parameters): approving harness requests
