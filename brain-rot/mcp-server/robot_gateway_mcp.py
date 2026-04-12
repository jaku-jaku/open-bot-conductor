#!/usr/bin/env python3
"""Stdio MCP server: tools map 1:1 to robot-gateway skills IPC (Unix-socket NDJSON).

Requires `robot-gateway` running with `ipc.skills` (default /tmp/rg-skills.sock).
Env: ROBOT_GATEWAY_IPC_SKILLS (override socket path).
     SKILLS_YAML             (path to config/skills.yaml, auto-detected).
"""

from __future__ import annotations

import json
import os
import socket
import uuid
from pathlib import Path
from typing import Any

import yaml
from mcp.server.fastmcp import FastMCP

mcp = FastMCP("robot-gateway")

# Keep in sync with robot-gateway/src/config.rs
ACTION_EXECUTE_SKILL = "execute_skill"
ACTION_TYPE_EXECUTE_SKILL = "brain_messages/action/ExecuteSkill"

# ---------------------------------------------------------------------------
# Gateway IPC helpers
# ---------------------------------------------------------------------------

def _socket_path() -> str:
    return os.environ.get("ROBOT_GATEWAY_IPC_SKILLS", "/tmp/rg-skills.sock").strip()


def _skills_line(obj: dict[str, Any], timeout_sec: float | None = None) -> dict[str, Any]:
    path = _socket_path()
    payload = json.dumps(obj, separators=(",", ":")) + "\n"
    to = timeout_sec if timeout_sec is not None else 310.0
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(to)
    try:
        sock.connect(path)
        sock.sendall(payload.encode("utf-8"))
        f = sock.makefile("r", encoding="utf-8")
        line = f.readline()
    finally:
        sock.close()
    if not line:
        return {"ok": False, "error": "empty reply from robot-gateway skills IPC"}
    try:
        return json.loads(line)
    except json.JSONDecodeError as e:
        return {"ok": False, "error": f"invalid JSON from gateway: {e}", "raw": line[:500]}


def _new_id(prefix: str) -> str:
    return f"{prefix}_{uuid.uuid4().hex[:12]}"


def _execute_skill(skill_id: str, inputs: dict[str, Any]) -> str:
    """Send an ExecuteSkill action goal for the given skill_id and inputs dict."""
    req: dict[str, Any] = {
        "op": "send_action_goal",
        "id": _new_id("skill"),
        "action": ACTION_EXECUTE_SKILL,
        "type": ACTION_TYPE_EXECUTE_SKILL,
        "goal": {
            "skill_type": skill_id,
            "inputs": json.dumps(inputs),
        },
    }
    r = _skills_line(req, timeout_sec=310.0)
    return json.dumps(r, indent=2)


# ---------------------------------------------------------------------------
# Load skills catalog from config/skills.yaml
# ---------------------------------------------------------------------------

def _find_skills_yaml() -> Path | None:
    env = os.environ.get("SKILLS_YAML")
    if env:
        return Path(env)
    candidates = [
        Path(__file__).resolve().parent.parent.parent / "config" / "skills.yaml",
        Path.cwd() / "config" / "skills.yaml",
    ]
    for p in candidates:
        if p.is_file():
            return p
    return None


def _load_skills_catalog() -> list[dict[str, Any]]:
    p = _find_skills_yaml()
    if p is None:
        return []
    with open(p) as f:
        doc = yaml.safe_load(f)
    if not doc or "skills" not in doc:
        return []
    return doc["skills"]


_TYPE_COERCE = {
    "str": str,
    "int": int,
    "float": float,
    "bool": bool,
}


def _coerce_value(value: Any, type_hint: str) -> Any:
    """Best-effort cast a value to the type described by the YAML type hint string."""
    if type_hint in _TYPE_COERCE:
        try:
            if type_hint == "bool" and isinstance(value, str):
                return value.lower() in ("true", "1", "yes")
            return _TYPE_COERCE[type_hint](value)
        except (ValueError, TypeError):
            return value
    return value


def _register_skill_tool(skill: dict[str, Any]) -> None:
    """Dynamically register an MCP tool for a single skill entry."""
    skill_id: str = skill["id"]
    skill_name: str = skill.get("name", skill_id.split("/")[-1])
    guidelines: str = skill.get("guidelines", "") or ""
    inputs_spec: dict[str, str] = skill.get("inputs", {}) or {}

    tool_name = f"robot_{skill_name}"

    if inputs_spec:
        params_doc = ", ".join(f"{k} ({v})" for k, v in inputs_spec.items())
        doc = f"{guidelines}\n\nParameters: {params_doc}" if guidelines else f"Parameters: {params_doc}"
    else:
        doc = guidelines or f"Execute the {skill_name} skill on the robot."

    if inputs_spec:
        def _make_handler(_sid: str, _spec: dict[str, str]):
            def handler(**kwargs: Any) -> str:
                coerced = {k: _coerce_value(v, _spec.get(k, "str")) for k, v in kwargs.items()}
                return _execute_skill(_sid, coerced)
            handler.__name__ = tool_name
            handler.__doc__ = doc
            # Build annotations so FastMCP exposes typed parameters.
            annotations: dict[str, Any] = {}
            for param, type_hint in _spec.items():
                py_type = _TYPE_COERCE.get(type_hint, str)
                annotations[param] = py_type
            annotations["return"] = str
            handler.__annotations__ = annotations
            return handler
        fn = _make_handler(skill_id, inputs_spec)
    else:
        def _make_no_input_handler(_sid: str):
            def handler() -> str:
                return _execute_skill(_sid, {})
            handler.__name__ = tool_name
            handler.__doc__ = doc
            return handler
        fn = _make_no_input_handler(skill_id)

    mcp.tool(name=tool_name)(fn)


# Register all skills from the YAML catalog at import time.
for _skill_entry in _load_skills_catalog():
    _register_skill_tool(_skill_entry)


# ---------------------------------------------------------------------------
# Generic gateway tools (kept for low-level access)
# ---------------------------------------------------------------------------

@mcp.tool()
def robot_start_drawing_skill() -> str:
    """Start the innate-os arm drawing skill (image → waypoints) via gateway IPC (no skill_id in payload)."""
    r = _skills_line(
        {"op": "start_drawing_skill", "id": _new_id("draw")},
        timeout_sec=310.0,
    )
    return json.dumps(r, indent=2)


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
