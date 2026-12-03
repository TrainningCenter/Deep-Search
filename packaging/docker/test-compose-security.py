#!/usr/bin/env python3
"""Assert that the supplied Compose deployment keeps the unauthenticated service private."""
import json
import subprocess

rendered = subprocess.run(
    ["docker", "compose", "config", "--format", "json"],
    check=True,
    capture_output=True,
    text=True,
)
config = json.loads(rendered.stdout)
service = config["services"]["deep-search"]
ports = service.get("ports", [])
assert any(
    port.get("target") == 4765
    and str(port.get("published")) == "4765"
    and port.get("host_ip") == "127.0.0.1"
    for port in ports
), f"service port must publish on host loopback only: {ports}"
assert service.get("read_only") is True, "container root filesystem must be read-only"
assert "ALL" in service.get("cap_drop", []), "container must drop all Linux capabilities"
assert "no-new-privileges:true" in service.get("security_opt", []), "no-new-privileges must be enabled"
assert any(
    "noexec" in item and "nosuid" in item
    for item in service.get("tmpfs", [])
), "temporary filesystem must be noexec,nosuid"

with open("Dockerfile", encoding="utf-8") as dockerfile:
    assert any(line.strip() == "USER 10001:10001" for line in dockerfile), (
        "Docker image must run as the dedicated non-root user"
    )

print("Docker host binding and hardening policy passed")
