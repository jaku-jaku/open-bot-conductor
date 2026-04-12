#!/usr/bin/env python3
"""Stdio MCP server: tools map 1:1 to robot-gateway skills IPC (TCP NDJSON).

Requires `robot-gateway` running with `ipc.skills` (default 127.0.0.1:9843).
Env: ROBOT_GATEWAY_IPC_SKILLS (override host:port).
"""

from __future__ import annotations

import json
import os
import socket
import uuid
from typing import Any

from mcp.server.fastmcp import FastMCP

mcp = FastMCP("robot-gateway")


def _parse_addr() -> tuple[str, int]:
    raw = os.environ.get("ROBOT_GATEWAY_IPC_SKILLS", "127.0.0.1:9843").strip()
    if ":" not in raw:
        return raw, 9843
    host, _, port_s = raw.rpartition(":")
    host = host.strip() or "127.0.0.1"
    return host, int(port_s)


def _skills_line(obj: dict[str, Any], timeout_sec: float | None = None) -> dict[str, Any]:
    host, port = _parse_addr()
    payload = json.dumps(obj, separators=(",", ":")) + "\n"
    to = timeout_sec if timeout_sec is not None else 310.0
    with socket.create_connection((host, port), timeout=to) as sock:
        sock.sendall(payload.encode("utf-8"))
        f = sock.makefile("r", encoding="utf-8")
        line = f.readline()
    if not line:
        return {"ok": False, "error": "empty reply from robot-gateway skills IPC"}
    try:
        return json.loads(line)
    except json.JSONDecodeError as e:
        return {"ok": False, "error": f"invalid JSON from gateway: {e}", "raw": line[:500]}


def _new_id(prefix: str) -> str:
    return f"{prefix}_{uuid.uuid4().hex[:12]}"


@mcp.tool()
def robot_get_available_skills() -> str:
    """Return the latched AvailableSkills message from the robot (via rosbridge), or null if none yet."""
    r = _skills_line({"op": "get_available_skills", "id": _new_id("g")}, timeout_sec=30.0)
    return json.dumps(r, indent=2)


@mcp.tool()
def robot_list_topics() -> str:
    """List all ROS topic names and types (requires rosapi + rosbridge on the robot)."""
    r = _skills_line({"op": "list_topics", "id": _new_id("t")}, timeout_sec=35.0)
    return json.dumps(r, indent=2)


@mcp.tool()
def robot_list_services() -> str:
    """List all ROS service names."""
    r = _skills_line({"op": "list_services", "id": _new_id("s")}, timeout_sec=35.0)
    return json.dumps(r, indent=2)


@mcp.tool()
def robot_list_nodes() -> str:
    """List all ROS node names."""
    r = _skills_line({"op": "list_nodes", "id": _new_id("n")}, timeout_sec=35.0)
    return json.dumps(r, indent=2)


@mcp.tool()
def robot_call_service(
    service: str,
    service_type: str | None = None,
    args_json: str | None = None,
) -> str:
    """Passthrough rosbridge `call_service`. Set `service_type` to the full ROS 2 service type string.

    `args_json` is optional JSON object for service request fields (e.g. "{}" for empty).
    """
    req: dict[str, Any] = {
        "op": "call_service",
        "id": _new_id("srv"),
        "service": service,
    }
    if service_type:
        req["type"] = service_type
    if args_json is not None and args_json.strip():
        req["args"] = json.loads(args_json)
    r = _skills_line(req, timeout_sec=65.0)
    return json.dumps(r, indent=2)


@mcp.tool()
def robot_send_action_goal(
    action: str,
    action_type: str,
    goal_json: str,
) -> str:
    """Passthrough rosbridge `send_action_goal` (e.g. execute_skill + brain_messages/action/ExecuteSkill).

    `goal_json` must be a JSON object matching the action goal type.
    """
    goal = json.loads(goal_json)
    req: dict[str, Any] = {
        "op": "send_action_goal",
        "id": _new_id("act"),
        "action": action,
        "type": action_type,
        "goal": goal,
    }
    r = _skills_line(req, timeout_sec=310.0)
    return json.dumps(r, indent=2)


if __name__ == "__main__":
    mcp.run()
