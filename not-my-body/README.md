# not-my-body

Agent skills and an MCP stdio bridge for **`robot-gateway`**, so tools like Cursor (and workflows around **`brain-rot`**) can list topics, call services, read cached `AvailableSkills`, and send action goals without talking to rosbridge WebSocket directly.

## Layout

| Path | Purpose |
|------|---------|
| `robot-gateway-ipc/SKILL.md` | Telemetry vs skills ports, NDJSON `op` shapes, env vars |
| `brain-rot-gateway/SKILL.md` | How `brain-rot` uses telemetry IPC, arm safety, control port |
| `mcp-server/robot_gateway_mcp.py` | MCP tools → TCP `ipc.skills` (default `127.0.0.1:9843`) |
| `mcp-server/requirements.txt` | `pip install -r` for the MCP server |
| `mcp-server/cursor-mcp.example.json` | Example Cursor MCP server entry |

## Using the Cursor agent skills

The repo includes **`.cursor/skills/`** symlinks to `robot-gateway-ipc/` and `brain-rot-gateway/` so Cursor can discover them. To use the same `SKILL.md` trees elsewhere, copy or symlink those directories into your user skills folder. Each folder must contain `SKILL.md` with YAML frontmatter (`name` + `description`).

## Running the MCP server

1. Start **`robot-gateway`** so skills IPC is listening (`config/robot-gateway.yaml` → `ipc.skills`, often `127.0.0.1:9843`).
2. Install deps: `pip install -r not-my-body/mcp-server/requirements.txt`
3. Register the server in Cursor MCP settings — see `mcp-server/cursor-mcp.example.json` (use an absolute path to `robot_gateway_mcp.py`).
4. Optional: set `ROBOT_GATEWAY_IPC_SKILLS` if the gateway binds elsewhere.

**brain-rot** continues to use **telemetry** IPC only (`BRAIN_ROT_IPC`, default `127.0.0.1:9842`). Use MCP or a small script against port **9843** for discovery and skill execution while developing.
