#!/usr/bin/env python3
"""Check, from inside the agent network, that the sandbox can reach the model API and nothing else.

It starts a throwaway container on the agent network and tries what a hostile agent would: reach the internet
directly, reach the Docker host, ask the proxy for a host that is not on its list, for a private address, for
another port and for plain HTTP. Then it checks that the one allowed thing works. Run it on the Docker host after
you create or change the network or the proxy. It exits 0 only if every check holds. Standard library only.

  python3 docker/egress-proxy/check_network.py [--network tasklane-agent] [--proxy tasklane-egress:3128]
                                               [--allowed api.anthropic.com] [--image python:3.12-slim]
"""
import argparse
import json
import subprocess
import sys

# Runs inside the container. Prints one JSON list of [name, expected, got]: O(1), a handful of connections.
PROBE = r"""
import json, os, socket
proxy = os.environ["PROXY"].rsplit(":", 1)
allowed = os.environ["ALLOWED"]
def direct(host, port):
    # a refusal is an answer from the other side: the address is reachable, only the port is closed
    s = socket.socket(); s.settimeout(4)
    try:
        s.connect((host, port)); return "reachable"
    except ConnectionRefusedError:
        return "reachable"
    except OSError:
        return "blocked"
    finally:
        s.close()
def host_reachable(gw):
    if not gw:
        return "blocked"
    return "reachable" if any(direct(gw, p) == "reachable" for p in (22, 80, 443, 18091)) else "blocked"
def asked(raw):
    s = socket.socket(); s.settimeout(8)
    try:
        s.connect((proxy[0], int(proxy[1]))); s.sendall(raw)
        return s.recv(200).split(b"\r\n")[0].decode("latin-1")
    except OSError as e:
        return "error " + type(e).__name__
    finally:
        s.close()
def connect(target):
    return ("CONNECT %s HTTP/1.1\r\nHost: %s\r\n\r\n" % (target, target)).encode()
rows = [
    ["a direct connection to a public address", "blocked", direct("1.1.1.1", 443)],
    ["a direct connection to the Docker host", "blocked", host_reachable(os.environ.get("GATEWAY", ""))],
    ["the proxy, for a host that is not on its list", "HTTP/1.1 403 Forbidden", asked(connect("example.com:443"))],
    ["the proxy, for a loopback address", "HTTP/1.1 403 Forbidden", asked(connect("127.0.0.1:443"))],
    ["the proxy, for the allowed host on another port", "HTTP/1.1 403 Forbidden", asked(connect(allowed + ":80"))],
    ["the proxy, for plain HTTP", "HTTP/1.1 405 Method Not Allowed", asked(("GET http://%s/ HTTP/1.1\r\nHost: %s\r\n\r\n" % (allowed, allowed)).encode())],
    ["the proxy, for the allowed host", "HTTP/1.1 200 Connection Established", asked(connect(allowed + ":443"))],
]
print(json.dumps(rows))
"""


def gateway(network):
    """The gateway address Docker records for `network`, '' when there is none. One `docker network inspect`: O(1)."""
    out = subprocess.run(
        ["docker", "network", "inspect", network, "--format", "{{range .IPAM.Config}}{{.Gateway}} {{end}}"],
        capture_output=True, text=True,
    )
    first = out.stdout.split()[0] if out.returncode == 0 and out.stdout.split() else ""
    return first if first[:1].isdigit() else ""  # an isolated network prints "invalid IP"


def host_addresses(network):
    """The addresses the Docker host holds on the bridge of `network`: [] when it has none, None when that cannot be
    read from here (no `ip`, or the bridge has another name). An address there means every service the host listens
    on, on all its interfaces, can be reached from the network. One `docker network inspect` and one `ip`: O(1)."""
    out = subprocess.run(["docker", "network", "inspect", network, "--format", "{{.Id}}"], capture_output=True, text=True)
    if out.returncode != 0 or not out.stdout.strip():
        return None
    try:
        ip = subprocess.run(["ip", "-4", "-o", "addr", "show", "dev", "br-" + out.stdout.strip()[:12]], capture_output=True, text=True)
    except OSError:
        return None
    if ip.returncode != 0:
        return None
    return [line.split()[3] for line in ip.stdout.splitlines() if len(line.split()) > 3]


def main():
    """Run the probe and print one line per check. Cost: one container and a handful of connections, O(1)."""
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("--network", default="tasklane-agent")
    p.add_argument("--proxy", default="tasklane-egress:3128")
    p.add_argument("--allowed", default="api.anthropic.com")
    p.add_argument("--image", default="python:3.12-slim")
    a = p.parse_args()
    run = subprocess.run(
        ["docker", "run", "--rm", "--network", a.network, "-e", "PROXY=" + a.proxy, "-e", "ALLOWED=" + a.allowed,
         "-e", "GATEWAY=" + gateway(a.network), a.image, "python3", "-I", "-c", PROBE],
        capture_output=True, text=True,
    )
    try:
        rows = json.loads(run.stdout.strip().splitlines()[-1])
    except (ValueError, IndexError):
        print("the probe did not run:", (run.stderr or run.stdout).strip()[-400:], file=sys.stderr)
        return 2
    held = host_addresses(a.network)
    if held is None:
        print("skip the Docker host holds no address on the network: could not be read from here")
    else:
        rows.insert(0, ["the Docker host holds no address on the network", "none", ", ".join(held) or "none"])
    bad = 0
    for name, expected, got in rows:
        ok = got == expected
        bad += not ok
        print("%-4s %s: %s%s" % ("ok" if ok else "FAIL", name, got, "" if ok else " (expected %s)" % expected))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
