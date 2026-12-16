# Global agent files

Open **Agents > Config... > Global files** on the Workspace host.
Search with `/` for a provider, filename, purpose or directory.
The selected file shows its full path and owners, including agents that can use it as a fallback.
A file's presence alone does not establish which settings were applied to a running agent.

## Locations

The [catalog](../crates/uniterm-server/src/providers/global_files.rs) covers the built-in provider IDs, including aliases, whether installed or absent.
The table shows default roots and examples of the files Uniterm recognizes.
Here `$XDG` means `XDG_CONFIG_HOME`, defaulting to `~/.config`.
The table links to upstream guidance and indicates where compatibility behavior comes from Uniterm itself.

| Agent | Default locations and examples | Overrides and shared files |
|---|---|---|
| [Claude Code](https://code.claude.com/docs/en/settings) | `~/.claude/` instructions, settings, keys, rules, agents and commands, plus `~/.claude.json` | `CLAUDE_CONFIG_DIR` for the directory. System instructions, managed settings and MCP under `/etc/claude-code` or `/Library/Application Support/ClaudeCode` on macOS |
| [Codex](https://developers.openai.com/codex/guides/agents-md) | `~/.codex/` instructions and override, `config.toml`, [hooks](https://developers.openai.com/codex/hooks), agents and [rules](https://developers.openai.com/codex/rules) | `CODEX_HOME` and system files in `/etc/codex` |
| [OpenCode](https://opencode.ai/docs/config/) | `$XDG/opencode/` instructions, JSON or JSONC settings, TUI, agents and commands | `OPENCODE_CONFIG` for an extra file, agents and commands under `OPENCODE_CONFIG_DIR`, system settings under `/etc/opencode` or `/Library/Application Support/opencode`, and [Claude instruction fallback](https://opencode.ai/docs/instructions/) |
| [Antigravity CLI](https://antigravity.google/docs/customization-discovery/?tab=cli) (`agy`) | `~/.gemini/antigravity-cli/` [settings](https://antigravity.google/docs/settings/) and keys, `~/.gemini/config/` hooks and MCP | `~/.gemini/AGENTS.md` and `GEMINI.md` |
| [Devin](../crates/uniterm-server/src/connectors/devin.rs) | `$XDG/devin/` instructions, `config.json`, agents and commands | Uniterm's connector and [CLI reference notes](https://github.com/Ar9av/agent-manual/blob/main/tools/devin-cli/README.md) |
| [Gemini CLI](https://geminicli.com/docs/cli/gemini-md/) | `~/.gemini/` instructions, settings, agents, commands and policies | `GEMINI_CLI_HOME` replaces the home prefix. [Managed settings](https://geminicli.com/docs/reference/configuration/) use `/etc/gemini-cli` or `/Library/Application Support/GeminiCli`, with `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` and `GEMINI_CLI_SYSTEM_SETTINGS_PATH` overrides |
| [Grok](https://github.com/xai-org/grok-build/blob/main/crates/codegen/xai-grok-pager/docs/user-guide/05-configuration.md) | `~/.grok/` instructions, `config.toml`, language servers, sandbox, hooks, agents and rules | `GROK_HOME` |
| [Kiro](https://kiro.dev/docs/cli/chat/configuration/) | `~/.kiro/settings/` CLI, MCP, permissions and sandbox | Steering, agents and hooks under `~/.kiro/` |
| [Cursor](https://cursor.com/guides/coding-agent-mcp) | `~/.cursor/` CLI config, MCP, hooks, agents, commands and existing [rules](https://forum.cursor.com/t/how-to-create-global-rules-for-cli/137916) | `CURSOR_CONFIG_DIR` |
| [Pi](https://docs.pi.dev/latest/configuration) | `~/.pi/agent/` instructions, settings, keys, MCP, models and system prompts | `PI_CODING_AGENT_DIR`, including uppercase `AGENTS.MD` and `CLAUDE.MD` fallbacks |
| [Oh My Pi](https://github.com/can1357/oh-my-pi/blob/main/docs/settings.md) (`omp`) | `~/.omp/agent/` YAML settings, legacy JSON, keys and MCP | [Context files](https://github.com/can1357/oh-my-pi/blob/main/docs/context-files.md), agents and rules in the same directory |
| [Copilot CLI](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-config-dir-reference) | `~/.copilot/` instructions, settings, MCP, language servers, providers, permissions, agents and hooks | `COPILOT_HOME` |
| [Kimi Code](https://moonshotai.github.io/kimi-code/en/configuration/config-files) | `~/.kimi-code/` settings and MCP, [legacy](https://moonshotai.github.io/kimi-cli/en/configuration/config-files.html) `~/.kimi/` and `~/.agents/AGENTS.md` | `KIMI_CODE_HOME`, `KIMI_SHARE_DIR` |
| [Factory Droid](https://docs.factory.com/cli/configuration/settings) | `~/.factory/` instructions, settings, MCP, hooks, droids and commands | Includes `settings.local.json` |
| [Amp](https://ampcode.com/docs/cli/settings) | `$XDG/amp/` instructions and JSON or JSONC settings | [Instructions](https://ampcode.com/docs/customize/agents-md) also at `$XDG/AGENTS.md` |
| [Hermes](https://github.com/NousResearch/hermes-agent/blob/main/website/docs/user-guide/features/personality.md) | `~/.hermes/config.yaml` and `SOUL.md` | `HERMES_HOME` |
| [Kilo](https://kilo.ai/docs/code-with-ai/platforms/cli) | `$XDG/kilo/` instructions, JSON or JSONC settings, TUI, agents and commands | OpenCode compatibility config and Claude instruction fallback |
| [Qoder and Qoder CLI](https://docs.qoder.com/cli/settings-reference) | `~/.qoder/` instructions, settings, agents, commands and rules | One entry per path for `qoder` and `qodercli` |

## Scope and limits

Uniterm uses absolute overrides from the Workspace server environment.
The catalog includes predefined locations and existing files in recognized directories, with up to 32 matches from the first 512 entries per directory and extension.
It does not recursively search the home directory, follow arbitrary includes or enumerate per-Project settings, login stores, environment files or individual launch overrides.
Some paths are version-specific or optional.
Use **Create & edit** only when you intend to introduce a new file.
The editor action rechecks the catalog, respects normal filesystem permissions and creates any missing file exclusively with user-only permissions.

Opening the tab requests a bounded snapshot.
Markdown previews use at most 64 KiB per file and 512 KiB in total.
Treat instructions as potentially private too.
Structured settings can contain credentials, so the client receives only their path and availability.
Use **Open in editor** to read them on the Workspace host and `r` to refresh the list.
