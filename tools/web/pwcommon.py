"""Shared Playwright bootstrap for the web sidecar (Piece 98).

The browser is microsoft/playwright Chromium with
Mattwmaster58/playwright_stealth applied to every page. Two
sandbox facts shape this module, both verified live 2026-11-12:

1. Egress proxy is IPv6-only and Chromium cannot use it directly.
   The proxy hostname resolves to an IPv6 address and Chromium's
   network stack fails the tunnel (ERR_TUNNEL_CONNECTION_FAILED,
   even with an IPv6-literal proxy). Python sockets connect fine,
   so the sidecar runs a tiny loopback forwarder: Chromium talks
   to 127.0.0.1 (IPv4, always works) and the forwarder relays the
   raw bytes to the proxy over IPv6. Credentials come from the
   HTTPS_PROXY environment variable at runtime — nothing is
   stored here.
2. The proxy MITMs TLS with the Hatch Sandbox Egress CA, which
   Chromium's NSS store does not trust (ERR_CERT_AUTHORITY_INVALID).
   Browser contexts are created with ignore_https_errors=True:
   the sidecar only reads public pages and treats them as
   untrusted text (cited as [web:N], never executed), and the
   egress proxy is a trusted MITM by design — every byte of this
   sandbox's traffic already passes through it.

System deps: none beyond what is already on the box — `ldd` on
the Chromium binary shows no missing libraries. The browsers
live in ~/.cache/ms-playwright (home, survives VM replacements);
`install-browser.sh` next to this file re-installs them with
curl, because `playwright install`'s own Node downloader fails
through this proxy while curl works.
"""

import os
import socket
import threading
from urllib.parse import urlparse

# Chromium launch flags for a headless sidecar.
CHROME_ARGS = ["--no-sandbox", "--disable-gpu", "--disable-dev-shm-usage"]


def proxy_credentials():
    """(server, username, password) for the egress proxy, from the
    environment — or None when the box has direct egress."""
    raw = (
        os.environ.get("HTTPS_PROXY")
        or os.environ.get("https_proxy")
        or os.environ.get("HTTP_PROXY")
        or os.environ.get("http_proxy")
        or ""
    )
    if not raw:
        return None
    u = urlparse(raw)
    if not u.hostname:
        return None
    return {
        "server": f"{u.scheme or 'http'}://{u.hostname}:{u.port or 3128}",
        "host": u.hostname,
        "port": u.port or 3128,
        "username": u.username,
        "password": u.password,
    }


def _relay(a: socket.socket, b: socket.socket) -> None:
    try:
        while True:
            data = a.recv(65536)
            if not data:
                break
            b.sendall(data)
    except OSError:
        pass
    finally:
        try:
            b.shutdown(socket.SHUT_WR)
        except OSError:
            pass


class _Forwarder:
    """127.0.0.1 -> egress-proxy relay (see module docstring). One
    listening socket, one thread per connection; daemon threads so
    the process exits cleanly after printing its JSON."""

    def __init__(self, creds: dict):
        self.creds = creds
        self.targets = socket.getaddrinfo(
            creds["host"], creds["port"], 0, socket.SOCK_STREAM
        )
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.port = self.sock.getsockname()[1]
        self.sock.listen(32)

    def _connect_target(self) -> socket.socket:
        last = None
        for _family, _type, _proto, _canon, addr in self.targets:
            try:
                s = socket.socket(_family, socket.SOCK_STREAM)
                s.connect(addr)
                return s
            except OSError as e:
                last = e
        raise OSError(f"forwarder: no proxy target reachable: {last}")

    def _handle(self, client: socket.socket) -> None:
        try:
            upstream = self._connect_target()
        except OSError:
            client.close()
            return
        threading.Thread(target=_relay, args=(client, upstream), daemon=True).start()
        threading.Thread(target=_relay, args=(upstream, client), daemon=True).start()

    def start(self) -> None:
        def serve() -> None:
            while True:
                try:
                    client, _ = self.sock.accept()
                except OSError:
                    return
                threading.Thread(target=self._handle, args=(client,), daemon=True).start()

        threading.Thread(target=serve, daemon=True).start()

    def proxy_dict(self) -> dict:
        return {
            "server": f"http://127.0.0.1:{self.port}",
            "username": self.creds.get("username"),
            "password": self.creds.get("password"),
        }


class Browser:
    """One headless stealth Chromium + one page, as a context
    manager. `page` is ready to navigate on entry; on exit the
    browser and the forwarder die with the process."""

    def __enter__(self):
        from playwright.sync_api import sync_playwright
        from playwright_stealth import Stealth

        self._fw = None
        creds = proxy_credentials()
        proxy = None
        if creds is not None:
            self._fw = _Forwarder(creds)
            self._fw.start()
            proxy = self._fw.proxy_dict()
        self._pw = sync_playwright().start()
        self.browser = self._pw.chromium.launch(
            headless=True, args=CHROME_ARGS, proxy=proxy
        )
        self.context = self.browser.new_context(ignore_https_errors=True)
        self.page = self.context.new_page()
        Stealth().apply_stealth_sync(self.page)
        return self.page

    def __exit__(self, *exc):
        try:
            self.browser.close()
        except Exception:
            pass
        try:
            self._pw.stop()
        except Exception:
            pass
        return False


def page_text(page, url: str, timeout_ms: int = 45000) -> tuple[str, str, str]:
    """Navigate and return (final_url, title, body_text). Raises on
    navigation failure; a challenge/block page is the caller's
    problem — it returns its text like any other page."""
    page.goto(url, timeout=timeout_ms)
    page.wait_for_timeout(1500)
    return page.url, (page.title() or ""), page.inner_text("body")
