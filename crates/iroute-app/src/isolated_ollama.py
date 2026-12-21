import http.client
import json
import os
import subprocess
import sys
import time

MAX_BODY = 64 * 1024
path = sys.argv[1]
if path not in ("/api/tags", "/api/show", "/api/chat"):
    sys.exit(2)
with open("/proc/net/route", encoding="ascii") as routes:
    next(routes, None)
    if any(line.split() and line.split()[0] != "lo" for line in routes):
        sys.exit(6)
if os.path.exists("/proc/net/ipv6_route"):
    with open("/proc/net/ipv6_route", encoding="ascii") as routes:
        if any(line.split() and line.split()[-1] != "lo" for line in routes):
            sys.exit(6)
payload = sys.stdin.buffer.read(256 * 1024 + 1)
if len(payload) > 256 * 1024:
    sys.exit(2)

os.mkdir("/tmp/models")
for name in ("blobs", "manifests"):
    os.symlink(f"/models/{name}", f"/tmp/models/{name}")

server = subprocess.Popen(
    ["/usr/local/bin/ollama", "serve"],
    cwd="/tmp",
    env={
        "HOME": "/tmp",
        "PATH": "/usr/local/bin:/usr/bin:/bin",
        "OLLAMA_HOST": "127.0.0.1:11434",
        "OLLAMA_MODELS": "/tmp/models",
        "OLLAMA_NO_CLOUD": "1",
        "OLLAMA_NUM_PARALLEL": "1",
        "OLLAMA_MAX_LOADED_MODELS": "1",
    },
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)
try:
    while True:
        if server.poll() is not None:
            sys.exit(3)
        connection = http.client.HTTPConnection("127.0.0.1", 11434, timeout=2)
        try:
            connection.connect()
        except ConnectionRefusedError:
            connection.close()
            time.sleep(0.05)
        else:
            connection.sock.settimeout(None)
            break
    method = "GET" if path == "/api/tags" else "POST"
    connection.request(method, path, payload if method == "POST" else None,
                       {"Content-Type": "application/json"})
    response = connection.getresponse()
    if response.status != 200:
        sys.exit(4)
    limit = 1024 * 1024 if path == "/api/show" else MAX_BODY
    body = response.read(limit + 1)
    if len(body) > limit:
        sys.exit(5)
    if path == "/api/show":
        raw = json.loads(body)
        keys = ("capabilities", "remote_host", "remote_model")
        compact = {key: raw[key] for key in keys if key in raw}
        compact["model_info"] = {
            key: value for key, value in raw.get("model_info", {}).items()
            if key.endswith(".context_length")
        }
        body = json.dumps(compact).encode()
    sys.stdout.buffer.write(body)
finally:
    if server.poll() is None:
        server.terminate()
        try:
            server.wait(timeout=1)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait()
