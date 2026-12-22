"""Local, read-only smoke test. Do not print or persist screen content."""
import argparse
import json
from pathlib import Path
import queue
import subprocess
import tempfile
import threading

parser = argparse.ArgumentParser()
parser.add_argument("bin", type=Path)
parser.add_argument("--headless", action="store_true")
args = parser.parse_args()
binary = args.bin.resolve()
helper = binary / "aerodive-native"

def native(op):
    output = subprocess.check_output([helper, op], input=b"{}\n", timeout=15)
    return json.loads(output)

def require(ok, label):
    if not ok:
        raise RuntimeError(label)
    print("PASS", label)

require(native("selftest") == "ok", "key mapping and geometry")
preferred = native("languages_ui")
require(isinstance(preferred, list) and all(isinstance(tag, str) for tag in preferred),
        "macOS preferred language bridge")
for tag, title in [("zh-CN", "指挥条"), ("zh-TW", "指令列"), ("en", "command bar"),
                   ("ja", "コマンドバー"), ("ko", "명령 모음")]:
    help_text = subprocess.check_output([binary / "aerodive", "--lang", tag, "--help"],
                                        timeout=15).decode("utf-8")
    require(title in help_text, "bundled CLI " + tag)

if not args.headless:
    permissions = native("permissions")
    for name in ("screen", "accessibility", "input"):
        require(permissions[name], name)
    require(native("geometry")["primary_rect"]["width"] > 0, "display")
    require(native("languages"), "Vision languages")
    require(native("windows"), "window enumeration")

with tempfile.TemporaryDirectory() as work:
    p = subprocess.Popen([binary / "aerodive", "--no-overlay", "--mode", "guide", "mcp"],
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE, cwd=work)
    replies = queue.Queue()

    def reader():
        for line in p.stdout:
            replies.put(json.loads(line))

    threading.Thread(target=reader, daemon=True).start()

    def rpc(i, method, **params):
        obj = dict(jsonrpc="2.0", method=method, params=params)
        if i is not None:
            obj["id"] = i
        p.stdin.write((json.dumps(obj) + "\n").encode())
        p.stdin.flush()
        if i is None:
            return
        response = replies.get(timeout=30)
        if response.get("id") != i or "result" not in response:
            raise RuntimeError("MCP failed: " + method)
        return response["result"]

    try:
        rpc(1, "initialize", protocolVersion="2024-11-05", capabilities={},
            clientInfo={"name":"local-smoke","version":"1"})
        rpc(None, "notifications/initialized")
        require(len(rpc(2, "tools/list")["tools"]) == 11, "MCP inventory")
        rpc(3, "ping")
        if not args.headless:
            for i in (4, 6):
                if i == 6:
                    rpc(5, "tools/call", name="desktop_stop", arguments={})
                result = rpc(i, "tools/call", name="desktop_inspect", arguments={"include_image":True})
                require(not result.get("isError") and any(c.get("type") == "image" and c.get("data")
                        for c in result["content"]), "capture" if i == 4 else "capture after stop")
    finally:
        p.stdin.close()
        try:
            p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()
