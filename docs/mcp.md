# Tools and agents

## MCP gateway

Sluice can stand between agents and MCP servers. Clients connect to `POST /mcp` with a Sluice key and see tools as `server__tool`. Off by default; [config/examples/mcp-demo.toml](../config/examples/mcp-demo.toml) runs a harmless bundled server.

Every call passes these checks in order: server allowed for this tenant, user, and role; tool on the allowlist; unchanged definition; arguments match the schema; approval if the risk requires it. Then it runs in an isolated process with limits on time, memory, CPU, and output.

- **Risk** comes only from your configuration. Undeclared tools count as `sensitive`; a server's own hints are ignored.
- **Changed definitions** are blocked until you review them with `sluice mcp accept SERVER TOOL`.
- **Approvals** cover one exact call. A different argument, user, or session needs a new one.
- **Retries.** An `Idempotency-Key` makes a repeated call return the recorded result. If a call's outcome is unknown, Sluice says so and does not run it again.

### Sandbox

Stdio servers run under [bubblewrap](https://github.com/containers/bubblewrap): no network, read-only system directories, a private `/tmp`, and none of the gateway's environment except names in `env_from`. This needs `bwrap` and unprivileged user namespaces. Some distributions and most container runtimes block those; Sluice then refuses to start the server rather than run it unprotected. `isolate = false` accepts that risk explicitly.

Network access is all or nothing per server.

Protocol support: MCP revision 2026-07-28, and servers or clients using the earlier `initialize` handshake.

## Agents

By default your agent owns its loop and Sluice routes each step, escalating to a stronger model after repeated failures.

Managed mode (`agent.managed_enabled`) runs the loop inside Sluice:

```sh
curl http://127.0.0.1:8787/v1/agent/runs -H "Authorization: Bearer $SLUICE_API_KEY" \
  -H "Content-Type: application/json" -d '{"model": "sluice-agent", "input": "Summarize the open issues"}'
```

Runs stop at limits on iterations, tool calls, time, and cost, or on repeating the same call. One that needs approval returns `approval_required`; approve it, then `POST /v1/agent/runs/{id}/resume`.
