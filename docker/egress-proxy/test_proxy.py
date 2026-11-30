"""The egress proxy is the only way out of the agent sandbox, so what it refuses matters more than what it lets
through. These tests start the real proxy on a local port and talk to it as an agent would."""
import importlib.util
import os
import pathlib
import socket
import socketserver
import threading
import time
import unittest
from unittest import mock

os.environ["ALLOW"] = "api.anthropic.com, Registry.NPMJS.org"
_spec = importlib.util.spec_from_file_location("egress_proxy", pathlib.Path(__file__).with_name("proxy.py"))
proxy = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(proxy)


class Echo(socketserver.BaseRequestHandler):
    """An upstream that answers in capitals, so a reply proves it came from the other side."""

    def handle(self):
        while True:
            data = self.request.recv(4096)
            if not data:
                return
            self.request.sendall(data.upper())


class Running:
    """A server on a free local port, stopped when the test ends."""

    def __init__(self, handler, server=socketserver.ThreadingTCPServer):
        self.server = server(("127.0.0.1", 0), handler)
        self.server.daemon_threads = True
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def stop(self):
        self.server.shutdown()
        self.server.server_close()


def dial(port):
    s = socket.socket()
    s.settimeout(3)
    s.connect(("127.0.0.1", port))
    return s


def head(s):
    """Read up to the blank line that ends the head of a response."""
    out = b""
    while b"\r\n\r\n" not in out:
        chunk = s.recv(1)
        if not chunk:
            break
        out += chunk
    return out


def ask(port, raw):
    """Send `raw` and return the status line the proxy answers with ('' when it just closes)."""
    s = dial(port)
    try:
        s.sendall(raw)
        return head(s).split(b"\r\n", 1)[0].decode("latin-1")
    finally:
        s.close()


def connect_line(target):
    return ("CONNECT %s HTTP/1.1\r\nHost: %s\r\n\r\n" % (target, target)).encode()


def resolves_to(*ips):
    """What socket.getaddrinfo answers for a name that has these addresses."""
    infos = []
    for ip in ips:
        v6 = ":" in ip
        infos.append((socket.AF_INET6 if v6 else socket.AF_INET, socket.SOCK_STREAM, 6, "", (ip, 443, 0, 0) if v6 else (ip, 443)))
    return infos


class Refusals(unittest.TestCase):
    def setUp(self):
        self.proxy = Running(proxy.Handler, proxy.Server)
        self.addCleanup(self.proxy.stop)

    def status(self, raw):
        return ask(self.proxy.port, raw)

    def refused(self, target):
        return self.status(connect_line(target)).startswith("HTTP/1.1 403")

    def test_the_allow_list_is_trimmed_and_lower_cased(self):
        self.assertEqual(proxy.ALLOW, {"api.anthropic.com", "registry.npmjs.org"})

    def test_only_connect_is_served(self):
        for raw in (
            b"GET http://api.anthropic.com/ HTTP/1.1\r\nHost: api.anthropic.com\r\n\r\n",
            b"POST http://api.anthropic.com/v1/messages HTTP/1.1\r\n\r\n",
            b"CONNECT\r\n\r\n",
            b"\r\n\r\n",
        ):
            self.assertTrue(self.status(raw).startswith("HTTP/1.1 405"), raw)

    def test_only_port_443_is_open(self):
        for target in (
            "api.anthropic.com:80",
            "api.anthropic.com:8443",
            "api.anthropic.com:22",
            "api.anthropic.com:0",
            "api.anthropic.com:abc",
            "api.anthropic.com",
        ):
            self.assertTrue(self.refused(target), target)

    def test_a_host_that_is_not_on_the_list_is_refused_however_it_is_dressed(self):
        for target in (
            "evil.example:443",
            "api.anthropic.com.evil.example:443",
            "xapi.anthropic.com:443",
            "anthropic.com:443",
            "api.anthropic.com.:443",
            "api.anthropic.com@evil.example:443",
            "evil.example:443@api.anthropic.com:443",
            "1.2.3.4:443",
            "169.254.169.254:443",
            "127.0.0.1:443",
            "localhost:443",
            "[::1]:443",
            "[::ffff:127.0.0.1]:443",
        ):
            self.assertTrue(self.refused(target), target)

    def test_an_allowed_name_that_resolves_to_an_inside_address_is_refused(self):
        for ip in (
            "10.0.0.5",
            "127.0.0.1",
            "169.254.169.254",
            "192.168.1.1",
            "172.16.0.9",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ):
            with mock.patch.object(socket, "getaddrinfo", return_value=resolves_to(ip)):
                self.assertTrue(self.refused("api.anthropic.com:443"), ip)

    def test_a_name_with_inside_and_public_addresses_is_reached_only_on_the_public_one(self):
        with mock.patch.object(socket, "getaddrinfo", return_value=resolves_to("10.0.0.5", "93.184.216.34")):
            self.assertEqual(proxy.public_address("api.anthropic.com", 443), (socket.AF_INET, ("93.184.216.34", 443)))
        with mock.patch.object(socket, "getaddrinfo", return_value=resolves_to("10.0.0.5", "127.0.0.1")):
            self.assertIsNone(proxy.public_address("api.anthropic.com", 443))
        with mock.patch.object(socket, "getaddrinfo", side_effect=socket.gaierror("no such host")):
            self.assertIsNone(proxy.public_address("api.anthropic.com", 443))

    def test_a_client_that_says_nothing_is_dropped_instead_of_holding_a_thread_for_ever(self):
        with mock.patch.object(proxy, "REQUEST_TIMEOUT", 0.3):
            s = dial(self.proxy.port)
            self.addCleanup(s.close)
            self.assertEqual(s.recv(1), b"")

    def test_a_client_that_never_ends_its_headers_is_refused(self):
        with mock.patch.object(proxy, "MAX_HEADERS", 3):
            raw = b"CONNECT api.anthropic.com:443 HTTP/1.1\r\nA: 1\r\nB: 2\r\nC: 3\r\n"  # no blank line
            self.assertTrue(self.status(raw).startswith("HTTP/1.1 431"))


class Tunnel(unittest.TestCase):
    def setUp(self):
        self.upstream = Running(Echo)
        self.proxy = Running(proxy.Handler, proxy.Server)
        self.addCleanup(self.upstream.stop)
        self.addCleanup(self.proxy.stop)
        patch = mock.patch.object(proxy, "public_address", return_value=(socket.AF_INET, ("127.0.0.1", self.upstream.port)))
        self.public = patch.start()
        self.addCleanup(patch.stop)

    def open(self, target):
        s = dial(self.proxy.port)
        self.addCleanup(s.close)
        s.sendall(connect_line(target))
        return s, head(s)

    def test_an_allowed_host_is_tunnelled_both_ways_whatever_the_case(self):
        for name in ("api.anthropic.com", "API.Anthropic.COM", "registry.npmjs.org"):
            s, answer = self.open(name + ":443")
            self.assertTrue(answer.startswith(b"HTTP/1.1 200"), name)
            s.sendall(b"hello")
            self.assertEqual(s.recv(5), b"HELLO", name)
        # each name was looked up in lower case, on port 443 and nowhere else
        self.assertEqual({c.args for c in self.public.call_args_list}, {("api.anthropic.com", 443), ("registry.npmjs.org", 443)})

    def test_an_upstream_that_cannot_be_reached_is_a_bad_gateway(self):
        closed = socket.socket()
        closed.bind(("127.0.0.1", 0))
        port = closed.getsockname()[1]
        closed.close()
        self.public.return_value = (socket.AF_INET, ("127.0.0.1", port))
        _, answer = self.open("api.anthropic.com:443")
        self.assertTrue(answer.startswith(b"HTTP/1.1 502"), answer)

    def test_a_tunnel_may_sit_idle_for_longer_than_a_client_gets_to_send_its_request(self):
        with mock.patch.object(proxy, "REQUEST_TIMEOUT", 0.3):
            s, answer = self.open("api.anthropic.com:443")
            self.assertTrue(answer.startswith(b"HTTP/1.1 200"))
            time.sleep(0.8)
            s.sendall(b"still here")
            self.assertEqual(s.recv(10), b"STILL HERE")


if __name__ == "__main__":
    unittest.main()
