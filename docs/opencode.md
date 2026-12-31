# OpenCode

OpenCode → Sluice → your providers, usually [9Router](9router.md).

1. Start Sluice with a configuration like [config/examples/opencode.toml](../config/examples/opencode.toml).
2. Create a key and export it where OpenCode runs:
   ```sh
   sluice key create --name opencode
   export SLUICE_API_KEY=...
   ```
3. Put [config/examples/opencode.json](../config/examples/opencode.json) in the project as `opencode.json`, or merge its `provider` block into `~/.config/opencode/opencode.json`.
4. Check it: `opencode run "say hello" </dev/null`. When scripting, close standard input as shown, or `opencode run` waits for it.

| Setting | Why |
| --- | --- |
| `model: sluice/sluice-coder` | Prefers models tagged `coding`; uses every model if none is tagged |
| `small_model: sluice/sluice-cheap` | Titles and summaries go to the cheapest eligible model |
| `limit.context` | OpenCode compacts its own history at this size. Set it no higher than your smallest pool model |

OpenCode sends its session ID, so Sluice keeps a session on one model, escalates after repeated failures, and applies session budgets. Failed tool results and identical repeated tool calls count as signs of no progress. Set `agent.gateway_block_on_no_progress = true` to stop such loops instead of only escalating.

**Verified:** OpenCode 2.4.2 against a local mock provider, covering streaming, fragmented tool-call arguments, a completed tool round trip, and session tracking. Live models were not tested.

If Sluice runs in a container and OpenCode on the host, keep `127.0.0.1:8787` with the port published. If both are in containers, use the service name.
