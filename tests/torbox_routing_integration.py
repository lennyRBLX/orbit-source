"""Download routing through a loopback TorBox and provider fixture."""

import hashlib
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.error import HTTPError, URLError
from urllib.parse import parse_qs, urlsplit
from urllib.request import Request, urlopen


ROOT = Path(__file__).resolve().parents[1]
BINARY = os.environ.get("ORBIT_TEST_BINARY", ROOT / "build/orbit-test")
FILE = b"\x7fFIH" + b"test" * 1023
VIKING_PAGE = "/pspkg-provider/vikingfile.com/metadata"
SECOND_PAGE = "/pspkg-provider/buzzheavier.com/metadata"
BUZZ_CHALLENGE = "/pspkg-provider/buzzheavier.com/challenge"
FILE_REDIRECT = "/pspkg-provider/vikingfile.com/file-redirect"
ARCHIVE_FILE = "/pspkg-provider/archive.org/fixture.pkg"
ARCHIVE_UNAVAILABLE = (b"<title>Item not available</title><h1>Item not available</h1>"
                       b"<p>The item is not available due to issues with the item's content.</p>")
BUZZ_REMOVED = b"<p>Try <strong>recovering this file</strong>.</p><button>Download file</button>"
GTA_SLUG = "grand-theft-auto-vi-14552"
GTA_HANDOFFS = ("86105", "86106", "86107")
DIRECT_HANDOFF = "86108"
PATCH_KEY = "a" * 64
PATCH_TITLES = {
    "PPSA03974": ("US", ["02.120.000", "02.500.200", "02.310.000", "02.310.100"]),
    "PPSA04029": ("EU", ["02.500.200"]),
    "CUSA16579": ("EU", ["01.09", "01.61"]),
}


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, payload, status=200, headers=None):
        self.send_response(status)
        self.send_header("Content-Length", str(len(payload)))
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(payload)

    def api(self, data, status=200):
        self.reply(json.dumps({"success": status == 200, "data": data}).encode(), status,
                   {"Content-Type": "application/json"})

    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        if self.path == "/services/xauthn/?op=login":
            result = {"success": True, "values": {"screenname": "Fixture", "cookies": {
                "logged-in-user": "fixture-user", "logged-in-sig": "fixture-signature",
            }}}
            self.reply(json.dumps(result).encode(), headers={"Content-Type": "application/json"})
            return
        if urlsplit(self.path).path == "/ps5/download.php" and self.server.pspkg_mode == "verified":
            link = parse_qs(urlsplit(self.path).query)["link_id"][0]
            self.server.calls.append("resolve:" + link)
            if (parse_qs(urlsplit(self.path).query).get("browser_type") != ["other"] or
                    time.monotonic() - self.server.resolver_opened < 1.5 or
                    self.headers.get("Cookie") != "PHPSESSID=refreshed-fixture" or
                    self.headers.get("Sec-Fetch-Site") != "same-origin" or
                    self.headers.get("Referer") != self.server.base + self.path or
                    parse_qs(body.decode()) != {"csrf": ["fixture-csrf"], "dl_action": ["resolve"]}):
                self.reply(b"", 403)
                return
            routes = {
                GTA_HANDOFFS[0]: self.server.base + VIKING_PAGE,
                GTA_HANDOFFS[1]: "https://gofile.io/d/not-supported",
                GTA_HANDOFFS[2]: self.server.base + FILE_REDIRECT,
                DIRECT_HANDOFF: self.server.base + "/mirror-1.pkg",
            }
            self.reply(json.dumps({"success": True, "url": routes[link]}).encode(),
                       headers={"Content-Type": "application/json"})
            return
        if self.path == "/api/internal/loadpatches":
            request = json.loads(body)
            title_id = request["titleid"]
            self.server.calls.append("patches:" + title_id)
            if request["key"] != PATCH_KEY or self.headers["Referer"] != self.server.base + "/" + title_id:
                self.reply(b"", 400)
                return
            version_field = "content_ver" if title_id.startswith("PPSA") else "version"
            versions = PATCH_TITLES[title_id][1]
            self.reply(json.dumps({"success": True, "titleid": title_id,
                                   "patches": [{version_field: v} for v in versions]}).encode(),
                       headers={"Content-Type": "application/json"})
            return
        if self.path != "/webdl/createwebdownload":
            self.reply(b"", 404)
            return
        self.server.calls.append("create")
        form = parse_qs(body.decode())
        if (self.headers.get_content_type() != "application/x-www-form-urlencoded" or
                self.headers.get("Authorization") != "Bearer orbit-test-fixture-key" or
                form.get("as_queued") != ["false"]):
            self.api(None, 422)
            return
        if self.server.pspkg_mode in ("supported", "public"):
            provider = ("https://gofile.io/d/addon-fixture" if self.server.pspkg_mode == "public" else
                        self.server.base + "/pspkg-provider/buzzheavier.com/file.pkg")
            if form.get("link") != [provider]:
                self.api(None, 400)
                return
            self.server.downloads = [{
                "id": 2, "original_url": provider,
                "download_present": True, "download_finished": True,
                "files": [{"id": 0, "short_name": "file.pkg", "size": len(FILE)}],
            }]
            self.api({"webdownload_id": 2})
        elif self.server.new_item and form.get("link") == [self.server.new_item["original_url"]]:
            self.server.downloads = [self.server.new_item]
            if self.server.create == "queued":
                self.server.downloads = []
                self.reply(b'{"success":false,"error":"DIFF_ISSUE","detail":"Download already queued.","data":null}', 400)
            elif self.server.rejection == "duplicate":
                self.reply(json.dumps({"success": False, "error": "DUPLICATE_ITEM", "data": None}).encode(), 409)
            elif self.server.rejection == "lost-response":
                self.close_connection = True
            else:
                self.api({"webdownload_id": self.server.new_item["id"]})
        elif self.server.rejection == "missing":
            self.reply(json.dumps({"success": False, "error": "SOURCE_NOT_FOUND",
                                   "detail": "File not found"}).encode(), 400,
                       {"Content-Type": "application/json"})
        elif self.server.rejection in ("ITEM_NOT_ALLOWED", "MONTHLY_LIMIT", "RATE_LIMIT_EXCEEDED", "UNKNOWN_ERROR", "AUTH_UNAVAILABLE"):
            status = {"ITEM_NOT_ALLOWED": 403, "UNKNOWN_ERROR": 500, "AUTH_UNAVAILABLE": 503}.get(self.server.rejection, 429)
            self.reply(json.dumps({"success": False, "error": self.server.rejection, "data": None}).encode(),
                       status, {"Content-Type": "application/json", "Retry-After": "61"})
        else:
            self.api(None, 400)

    def do_GET(self):
        path = urlsplit(self.path).path
        if path == "/user/me":
            self.api({"id": 1} if self.server.key != "invalid" else None,
                     401 if self.server.key == "invalid" else 200)
        elif path == "/webdl/hosters":
            self.api(self.server.hosters)
        elif path == "/webdl/checkcached":
            params = parse_qs(urlsplit(self.path).query)
            self.server.cache_queries.append(params)
            digest = self.server.cache_hash
            if self.headers.get("Authorization") != "Bearer orbit-test-fixture-key":
                self.api(None, 401)
            elif self.server.cache_issue == "throttled" and len(self.server.cache_queries) == 1:
                self.reply(b'{"success":false,"error":"RATE_LIMIT_EXCEEDED","data":null}', 429,
                           {"Content-Type": "application/json", "Retry-After": "2"})
            else:
                name = "file.pkg" if self.server.pspkg_mode else "provider.pkg"
                name = {"wrong-name": "different.pkg", "unsupported": "provider.iso"}.get(self.server.cache_issue, name)
                size = len(FILE) + (1 if self.server.cache_issue == "wrong-size" else 0)
                data = {digest: {"hash": digest, "name": name, "size": size,
                                 "files": [{"short_name": name, "size": size}]}}
                if digest not in params.get("hash", []):
                    data = {}
                # TorBox includes Retry-After even on successful cache lookups.
                self.reply(json.dumps({"success": True, "data": data}).encode(),
                           headers={"Content-Type": "application/json", "Retry-After": "61"})
        elif path == "/webdl/mylist":
            params = parse_qs(urlsplit(self.path).query)
            if self.server.paged_account and "id" not in params:
                offset = int(params.get("offset", ["0"])[0])
                limit = int(params.get("limit", ["1000"])[0])
                self.server.calls.append("page:" + str(offset))
                items = self.server.downloads[offset:offset + limit]
                if params.get("files") == ["false"]:
                    items = [{k: v for k, v in item.items() if k != "files"} for item in items]
                self.api(items)
                return
            if "bypass_cache" not in params:
                self.server.calls.append("metadata-list")
                self.api(self.server.downloads)
                return
            self.server.calls.append("list")
            self.server.polls += 1
            if self.server.transient and self.server.polls == 1:
                self.api(None, 503)
                return
            items = self.server.downloads
            if self.server.new_item and (not items or
                    (self.server.create == "delayed-listing" and self.server.polls == 2)):
                self.reply(b'{"success":true,"error":"ITEM_NOT_FOUND","data":null}', 404,
                           {"Content-Type": "application/json", "Retry-After": "61"})
                return
            if self.server.processing:
                first_item_poll = 2 if self.server.transient or self.server.new_item else 1
                if self.server.polls == first_item_poll or self.server.processing == "hold":
                    items = [dict(item, download_present=False, download_finished=False,
                                  download_state="downloading", progress=0.2) for item in items]
                elif self.server.processing == "failed":
                    items = [dict(item, download_present=False, download_finished=False,
                                  download_state="failed", error="upstream failed") for item in items]
            ids = parse_qs(urlsplit(self.path).query).get("id")
            if ids:
                items = next((item for item in items if str(item["id"]) == ids[0]), None)
            self.api(items)
        elif path == "/queued/getqueued":
            self.server.calls.append("queue")
            if self.server.create == "queued" and parse_qs(urlsplit(self.path).query).get("type") == ["webdl"]:
                self.server.downloads = [self.server.new_item]
                digest = hashlib.md5(self.server.new_item["original_url"].encode()).hexdigest()
                self.api([{"id": 89, "hash": digest}])
            else:
                self.api([])
        elif path == "/webdl/requestdl":
            self.api(self.server.base + "/torbox-file")
        elif path == "/api/internal/search":
            title_id = parse_qs(urlsplit(self.path).query)["term"][0]
            self.server.calls.append("search:" + title_id)
            results = [{"titleid": "PPSA99999", "name": "Unrelated result", "region": "JP"},
                       {"titleid": title_id, "name": "Cyberpunk 2077", "region": PATCH_TITLES[title_id][0]}]
            self.reply(json.dumps({"success": True, "results": results}).encode(),
                       headers={"Content-Type": "application/json"})
        elif path[1:] in PATCH_TITLES:
            title_id = path[1:]
            if title_id.startswith("PPSA"):
                params = f'data-titleid="{title_id}" data-key="{PATCH_KEY}"'
            else:
                params = f"""data-loadparams="{{ 'titleid': '{title_id}', 'key': '{PATCH_KEY}' }}" """
            self.reply(f'<div id="dynpatch" {params}></div>'.encode(), headers={"Content-Type": "text/html"})
        elif path == "/ps4/ps4-games-list":
            self.reply(b'<a href="/ps4/cyberpunk-2077-13811.html">Cyberpunk 2077</a>')
        elif path == "/ps5/ps5-games-list":
            if self.server.pspkg_mode in ("pages", "pages-missing", "verified"):
                self.reply(f'<a href="/ps5/{GTA_SLUG}.html">Grand Theft Auto VI (GTA 6)</a>'.encode())
            else:
                self.reply(b'<a href="/ps5/cyberpunk-2077-ultimate-edition-13811.html">Cyberpunk 2077 Ultimate Edition</a>')
        elif path == f"/ps5/download-{GTA_SLUG}.html":
            public = (f'<section><h3>Backports</h3><a href="{self.server.base}{SECOND_PAGE}">Mirror</a></section>'
                      if self.server.pspkg_mode == "verified" else "")
            self.reply((public + '<h3 class="dpx-edition-title">PPSA38500 01.002.001 PKG</h3>'
                       '<div class="dpx-gate" data-field-id="29356">Awaiting verification</div>').encode(),
                       headers={"Content-Type": "text/html"})
        elif path in ("/ps5/download-cyberpunk-2077-ultimate-edition-13811.html",
                      "/ps4/download-cyberpunk-2077-13811.html"):
            if self.server.pspkg_mode == "public":
                self.reply(('<div class="dpx-edition-body"><span class="dpx-group-label">Base Game</span>'
                            '<a href="/mirror-1.pkg">Mirror</a><a href="/mirror-1.pkg">Duplicate</a>'
                            '<span class="dpx-group-label">DLC</span><a href="/mirror-2.pkg">Mirror</a>'
                            '<a href="https://gofile.io/d/addon-fixture">GoFile</a></div>').encode(),
                           headers={"Content-Type": "text/html"})
            elif getattr(self.server, "pspkg_missing", False):
                self.reply(b"<title>Missing</title>", 404, {"Content-Type": "text/html"})
            else:
                headings = ["PPSA04029 v02.120 EUR PKG", "PPSA04029 v02.120 EUR PKG",
                            "PPSA04029 v02.120 EUR PKG", "PPSA04027 ZSTD", "PPSA04029 PKG"]
                if self.server.pspkg_mode == "patches-ps5":
                    headings = ["PPSA03974 v2.12 PKG", "PPSA04029 02.500.200 PKG",
                                "PPSA03974 02.310 PKG", "PPSA03974 PKG"]
                elif self.server.pspkg_mode == "patches-ps4":
                    headings = ["CUSA16579 v1.09 PKG", "CUSA16579 v1.61 PKG", "CUSA16579 PKG"]
                elif self.server.pspkg_mode == "metadata":
                    headings[0] = "PPSA04029 EUR PKG"
                if self.server.pspkg_mode == "unavailable":
                    headings.append("PPSA04029 PKG")
                gates = "".join(f'<h3 class="dpx-edition-title">{heading}</h3>'
                                f'<div class="dpx-gate" data-field-id="{i}">Awaiting verification</div>'
                                for i, heading in enumerate(headings, 1))
                self.reply(gates.encode(), headers={"Content-Type": "text/html"})
        elif path in ("/ps5/download.php", "/ps4/download.php"):
            self.server.calls.append(self.path)
            routes = {
                "1": "/pspkg-provider/vikingfile.com/file.pkg",
                "5": "/pspkg-provider/vikingfile.com/rejected.pkg",
                "2": "http://127.0.0.2/file.pkg",
                "3": "/pspkg-provider/buzzheavier.com/file.pkg",
            }
            if self.server.pspkg_mode == "unavailable":
                routes["2"] = ARCHIVE_FILE
                routes["3"] = SECOND_PAGE
                routes["6"] = BUZZ_CHALLENGE
            if self.server.pspkg_mode in ("pages", "pages-missing", "verified"):
                link = parse_qs(urlsplit(self.path).query)["link_id"][0]
                expected = "verified-fixture" if link == GTA_HANDOFFS[0] else "refreshed-fixture"
                verified = self.server.pspkg_mode == "verified" and self.headers.get("Cookie") == "PHPSESSID=" + expected
                markup = b'<button>Continue to Download</button>'
                headers = {"Content-Type": "text/html"}
                if verified:
                    self.server.resolver_opened = time.monotonic()
                    markup += b'<script>const CSRF_TOKEN = "fixture-csrf"; var TOTAL = 0;</script>'
                    headers["Set-Cookie"] = "PHPSESSID=refreshed-fixture; Path=/; HttpOnly"
                self.reply(markup, headers=headers)
            elif self.path.endswith("route=expired"):
                self.reply(b"<p>Verification required</p>", 403, {"Content-Type": "text/html"})
            else:
                self.reply(b"", 302, {"Location": routes[self.path.rsplit("=", 1)[-1]]})
        elif path == "/catalogue.json":
            packages = [{"title": "Provider page fixture", "titleId": "PPSA98765", "category": "game",
                         "downloadLinks": [{"name": "Provider", "url": self.server.base + "/provider"}]}]
            if self.server.archive_availability:
                packages[0]["downloadLinks"] = [{"name": "Archive.org", "url": self.server.base + ARCHIVE_FILE}]
            if self.server.mirrors:
                packages[0].update(filename="provider.pkg", sizeBytes=len(FILE), checksum=hashlib.sha256(FILE).hexdigest(),
                                   downloadLinks=[{"name": f"Mirror {i}", "url": f"{self.server.base}/mirror-{i}.pkg"}
                                                  for i in (1, 2)])
            self.reply(json.dumps({"packages": packages}).encode(), headers={"Content-Type": "application/json"})
        elif path == "/provider":
            self.server.calls.append(path)
            if self.server.original_fails:
                self.reply(b"<h1>FiLe <b>not</b> found</h1>", 404, {"Content-Type": "text/html"})
            else:
                self.reply(b"", 302, {"Location": "/original"})
        elif path == VIKING_PAGE:
            self.server.calls.append(path)
            if self.headers.get("Range") or self.headers.get("Cookie"):
                self.reply(b"", 416)
                return
            name = ("CODENAME-VICE-Compressed.7z" if self.server.pspkg_mode in ("pages", "pages-missing", "verified")
                    else "02.120 PPSA04029-[DLPSGAME.COM].rar")
            self.reply(f'<div id="file-information"><h2 id="filename">{name}</h2>'
                       '<p id="size">199.55 GB</p></div>'.encode(),
                       headers={"Content-Type": "text/html"})
        elif path == SECOND_PAGE:
            self.server.calls.append(path)
            if self.server.pspkg_mode in ("unavailable", "pages-missing"):
                self.reply(BUZZ_REMOVED, 403, {"Content-Type": "text/html"})
            else:
                self.reply(b'<h1 id="filename">backup-fixture.7z</h1><p id="size">1 GB</p>',
                           headers={"Content-Type": "text/html"})
        elif path == BUZZ_CHALLENGE:
            self.reply(BUZZ_REMOVED, 403, {"Content-Type": "text/html", "cf-mitigated": "challenge"})
        elif path == FILE_REDIRECT:
            self.server.calls.append(path)
            self.reply(b"", 302, {"Location": "/original"})
        elif path in ("/original", "/torbox-file", "/mirror-1.pkg", "/mirror-2.pkg") or path.startswith("/pspkg-provider/"):
            self.server.calls.append(path)
            if path == ARCHIVE_FILE and "logged-in-sig=fixture-signature" not in self.headers.get("Cookie", ""):
                status = self.server.archive_availability or 403
                self.reply(ARCHIVE_UNAVAILABLE, status, {"Content-Type": "text/html"})
                return
            if (path == "/original" and self.server.original_fails) or path == self.server.dead_mirror:
                self.reply(b"<h1>File not found</h1>", 404, {"Content-Type": "text/html"})
                return
            start, end = 0, len(FILE) - 1
            requested = self.headers.get("Range")
            headers = {"Content-Type": "application/octet-stream", "ETag": json.dumps(path)}
            if self.server.browser and path == "/original":
                headers["Content-Disposition"] = 'attachment; filename="provider.pkg"'
            if requested:
                first, last = requested.removeprefix("bytes=").split("-")
                start, end = int(first), min(end, int(last)) if last else end
                headers["Content-Range"] = f"bytes {start}-{end}/{len(FILE)}"
            payload = FILE[start:end + 1]
            if path == "/torbox-file" and self.server.truncate and len(payload) > 1:
                self.send_response(206 if requested else 200)
                self.send_header("Content-Length", str(len(payload)))
                for key, value in headers.items():
                    self.send_header(key, value)
                self.end_headers()
                self.wfile.write(payload[:len(payload) // 2])
                return
            self.reply(payload, 206 if requested else 200, headers)
        else:
            self.reply(b"", 404)

    do_HEAD = do_GET


def wait_for(check, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.1)
    raise AssertionError("Timed out waiting for Orbit")


class TorBoxRouting(unittest.TestCase):
    def run_download(self, hosters, *, cached=False, truncate=False, original_fails=False, explicit=None,
                     browser=False, processing=None, rejection=None, key="valid", interrupt=None,
                     transient=False, mirrors=False, pspkg=None, check_cache=False, archive_availability=False,
                     account_only=False, enforce_minimum=False, create=None, paged_account=False, cache_issue=None):
        with tempfile.TemporaryDirectory() as temp, ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as fixture:
            fixture.base = f"http://127.0.0.1:{fixture.server_port}"
            fixture.calls = []
            fixture.check_cache = check_cache
            fixture.paged_account = paged_account
            fixture.cache_issue = cache_issue
            fixture.enforce_minimum = enforce_minimum
            fixture.cache_queries = []
            cache_url = "/pspkg-provider/buzzheavier.com/file.pkg" if pspkg else "/provider"
            fixture.cache_hash = (hashlib.md5((fixture.base + cache_url).encode()).hexdigest()
                                  if (cached and not account_only) or pspkg == "supported" else "")
            fixture.hosters = hosters
            fixture.downloads = []
            fixture.create = create
            fixture.new_item = None
            fixture.original_fails = original_fails
            fixture.truncate = truncate
            fixture.browser = browser or mirrors or archive_availability
            fixture.archive_availability = archive_availability
            fixture.mirrors = mirrors
            fixture.dead_mirror = None
            fixture.processing = processing
            fixture.rejection = rejection
            fixture.key = key
            fixture.polls = 0
            fixture.transient = transient
            fixture.pspkg_mode = pspkg
            fixture.pspkg_missing = pspkg == "missing"
            thread = threading.Thread(target=fixture.serve_forever, daemon=True)
            thread.start()
            try:
                with socket.socket() as sock:
                    sock.bind(("127.0.0.1", 0))
                    port = sock.getsockname()[1]
                root = Path(temp).resolve()
                drive = root / "drive"
                drive.mkdir()
                (drive / "homebrew").mkdir()
                original_url = fixture.base + "/original"
                if create:
                    original_url += "?file=a%2Bb&part=1"
                env = dict(os.environ, ORBIT_TEST_URL=original_url, ORBIT_TEST_SIZE=str(len(FILE)),
                           ORBIT_TEST_SOURCE="archive", ORBIT_TEST_TORBOX_URL=fixture.base)
                env.pop("ORBIT_TEST_ALLOW_SMALL_TORBOX", None)
                if not enforce_minimum:
                    env["ORBIT_TEST_ALLOW_SMALL_TORBOX"] = "1"
                if fixture.browser:
                    env["ORBIT_TEST_CATALOGUE_URL"] = fixture.base + "/catalogue.json"
                if archive_availability:
                    env["ORBIT_TEST_ARCHIVE_URL"] = fixture.base
                if pspkg:
                    anchor = lambda value: f'<a href="download.php?route={value}">Download</a>'
                    reveal = {"success": True, "fields": {
                        str(i): anchor(link) for i, link in enumerate(("1", "2", "3", "5", "expired"), 1)
                    }}
                    reveal["fields"]["4"] = (
                        '<ul class="dpx-meta"><li class="dpx-meta-row dpx-meta-password">'
                        '<span class="dpx-label">Password:</span><strong class="dpx-password dp-password">'
                        'fixture &amp; password</strong></li><li class="dpx-meta-row dpx-meta-size">'
                        '<span class="dpx-label">Size:</span> <strong>100.29 GB</strong></li></ul>'
                        '<span class="dpx-group-label"><i></i> Base Game</span>' + anchor("5")
                    )
                    reveal["fields"]["999"] = '<a href="download.php?route=not-this-listing">Unrelated</a>'
                    if pspkg == "supported":
                        reveal["fields"]["3"] = '<span class="dpx-group-label">DLC</span>' + anchor("3")
                    if pspkg == "metadata":
                        reveal["fields"]["1"] = f'<a href="{fixture.base}{VIKING_PAGE}">Viki</a>'
                    if pspkg == "unavailable":
                        reveal["fields"]["6"] = anchor("6")
                    if pspkg in ("pages", "pages-missing", "verified"):
                        handoffs = (*GTA_HANDOFFS, DIRECT_HANDOFF) if pspkg == "verified" else GTA_HANDOFFS
                        reveal["fields"] = {"29356": "".join(
                            f'<a href="download.php?edition_id=29356&amp;link_id={link_id}&amp;game_id=14552">Provider</a>'
                            for link_id in handoffs)}
                    if pspkg.startswith("patches-"):
                        routes = ("1", "3", "2", "expired") if pspkg == "patches-ps5" else ("1", "3", "expired")
                        reveal["fields"] = {str(i): anchor(link) for i, link in enumerate(routes, 1)}
                    env.update(ORBIT_TEST_PSPKG_HTML=json.dumps(reveal))
                    if pspkg == "verified":
                        cookie_db = root / "browser-cookies.db"
                        with sqlite3.connect(cookie_db) as db:
                            db.execute("CREATE TABLE Cookie (name, value, domain, path, expires, session, secure)")
                            db.executemany("INSERT INTO Cookie VALUES (?, ?, ?, '/', 0, 1, 0)", [
                                ("PHPSESSID", "verified-fixture", "127.0.0.1"),
                                ("unrelated", "not-for-orbit", "127.0.0.1"),
                            ])
                        env["ORBIT_TEST_PSPKG_COOKIES"] = str(cookie_db)
                    if pspkg == "patches-ps4":
                        env.update(ORBIT_TEST_PSPKG_PS4_URL=fixture.base + "/ps4/",
                                   ORBIT_TEST_ORBISPATCHES_URL=fixture.base)
                    else:
                        env["ORBIT_TEST_PSPKG_PS5_URL"] = fixture.base + "/ps5/"
                    if pspkg == "patches-ps5":
                        env["ORBIT_TEST_PROSPEROPATCHES_URL"] = fixture.base
                    if pspkg == "cancel":
                        env["ORBIT_TEST_PSPKG_DELAY_MS"] = "1500"
                    if pspkg == "expire":
                        env["ORBIT_TEST_PSPKG_TTL"] = "0"
                    if pspkg == "empty":
                        env["ORBIT_TEST_PSPKG_HTML"] = json.dumps({"success": True, "fields": {"1": "<p>No links</p>"}})
                with (root / "log").open("w+") as log:
                    service = subprocess.Popen(
                        [BINARY, "--port", str(port), "--storage", str(drive), "--state", str(root / "state")],
                        cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT,
                    )
                    try:
                        if pspkg:
                            self.check_pspkg(port, fixture, pspkg, drive)
                        else:
                            self.check_download(port, fixture, original_url, cached, explicit, drive, interrupt)
                    except Exception:
                        log.seek(0)
                        print(log.read())
                        raise
                    finally:
                        service.terminate()
                        service.wait(timeout=15)
            finally:
                fixture.shutdown()
                thread.join()
        return fixture.calls

    def check_pspkg(self, port, fixture, mode, drive):
        token = ""

        def call(path, body=None):
            headers = {"Content-Type": "application/json"}
            if token:
                headers["Authorization"] = "Bearer " + token
            data = None if body is None else json.dumps(body).encode()
            with urlopen(Request(f"http://127.0.0.1:{port}/api/v1{path}", data, headers),
                         timeout=15 if path == "/catalog" else 3) as reply:
                return json.load(reply)

        def connect():
            try:
                return call("/session")["token"]
            except URLError:
                return None

        token = wait_for(connect)
        call("/debrid", {"action": "connect", "apiKey": "orbit-test-fixture-key"})
        wait_for(lambda: call("/debrid")["connected"])
        release = wait_for(lambda: next((r for r in call("/catalog") if r["provider"] == "PSPKG"), None))
        title = call("/community-title?release=" + release["id"])
        self.assertEqual([row["id"] for row in title["pspkg"]], [release["id"]])
        status = call("/browser", {"action": "pspkg-links", "releaseId": release["id"],
                                    "gameId": release["gameId"]})
        if mode == "cancel":
            call("/browser", {"action": "cancel", "id": status["id"]})
        status = wait_for(lambda: result if not (result := call("/browser"))["active"] else None)
        self.assertEqual(status["pspkgGameId"], release["gameId"])
        if mode == "verified":
            choices = {link["handoffId"]: link for link in status["pspkgLinks"] if "handoffId" in link}
            public = [link for link in status["pspkgLinks"] if "handoffId" not in link]
            self.assertEqual([(link["contentKind"], link["providerHost"]) for link in public],
                             [("addon", "buzzheavier.com")])
            self.assertTrue(public[0]["optionId"])
            first = choices[GTA_HANDOFFS[0]]
            self.assertEqual(first["reason"], "")
            self.assertEqual(first["filename"], "CODENAME-VICE-Compressed.7z")
            self.assertEqual(first["sizeBytes"], 199_550_000_000)
            self.assertTrue(first["torboxAvailable"])
            external = choices[GTA_HANDOFFS[1]]
            self.assertEqual((external["providerHost"], external["reason"], external["externalUrl"]),
                             ("gofile.io", "", "https://gofile.io/d/not-supported"))
            self.assertEqual(choices[GTA_HANDOFFS[2]]["reason"], "verify-required")
            self.assertTrue(first["optionId"])
            self.assertTrue(external["optionId"])
            self.assertNotEqual(choices[GTA_HANDOFFS[2]]["optionId"], first["optionId"])
            direct = choices[DIRECT_HANDOFF]
            self.assertEqual((direct["filename"], direct["sizeExact"], direct["reason"]), ("mirror-1.pkg", True, ""))
            self.assertTrue(direct["optionId"])
            self.assertEqual(call("/downloads"), [])
            self.assertEqual(list((drive / "homebrew").iterdir()), [])
            return
        if mode == "public":
            self.assertEqual([(r["contentKind"], r.get("filename")) for r in status["pspkgLinks"]],
                             [("game", "mirror-1.pkg"), ("addon", "mirror-2.pkg"), ("addon", None)])
            self.assertTrue(all(r.get("optionId") for r in status["pspkgLinks"]))
            self.assertEqual(call("/downloads"), [])
            addon = status["pspkgLinks"][-1]
            self.assertEqual(addon["externalUrl"], "https://gofile.io/d/addon-fixture")
            self.assertTrue(addon["torboxAvailable"])
            call("/browser", {"action": "pspkg-download", "releaseId": release["id"],
                              "linkId": addon["optionId"], "storageId": "desktop", "delivery": "torbox"})
            job = wait_for(lambda: next((j for j in call("/downloads") if j["status"] in ("complete", "error")), None))
            self.assertEqual((job["releaseId"], job["delivery"], job["status"]), (addon["optionId"], "torbox", "complete"), job)
            self.assertIn("DLC", job["title"])
            return
        if mode in ("pages", "pages-missing"):
            self.assertIn("Grand Theft Auto VI", release["title"])
            self.assertEqual(status["pspkgStatus"], "verify-required")
            self.assertEqual([link["handoffId"] for link in status["pspkgLinks"]], list(GTA_HANDOFFS))
            pages = [{"handoffId": link_id, "providerUrl": fixture.base + path}
                     for link_id, path in zip(GTA_HANDOFFS, (VIKING_PAGE, SECOND_PAGE, FILE_REDIRECT))]
            request = {"id": status["id"], "releaseId": release["id"], "pages": pages}
            endpoint = "/browser/pspkg-pages"
            for invalid, code in ((dict(request, id="stale"), 409),
                                  (dict(request, pages=[dict(pages[0], providerUrl=fixture.base + "/original")]), 400),
                                  (dict(request, pages=[pages[0], pages[0]]), 400)):
                with self.assertRaises(HTTPError) as rejected:
                    call(endpoint, invalid)
                self.assertEqual(rejected.exception.code, code)
                rejected.exception.close()
            call(endpoint, request)
            result = wait_for(lambda: value if not (value := call("/browser"))["active"] else None)
            self.assertEqual(result["pspkgStatus"], "partial", result)
            choices = {link["handoffId"]: link for link in result["pspkgLinks"]}
            first, redirect = choices[GTA_HANDOFFS[0]], choices[GTA_HANDOFFS[2]]
            self.assertEqual((first["filename"], first["version"], first["sizeBytes"],
                              first["sizeExact"], first["torboxAvailable"]),
                             ("CODENAME-VICE-Compressed.7z", "01.002.001", 199_550_000_000, False, True))
            if mode == "pages-missing":
                self.assertNotIn(GTA_HANDOFFS[1], choices)
            else:
                second = choices[GTA_HANDOFFS[1]]
                self.assertEqual((second["filename"], second["sizeBytes"]), ("backup-fixture.7z", 1_000_000_000))
            self.assertEqual(redirect["reason"], "verify-required")
            self.assertNotIn("providerHost", redirect)
            self.assertEqual(call("/downloads"), [])
            self.assertEqual(list((drive / "homebrew").iterdir()), [])
            return
        if mode in ("cancel", "expire", "empty", "missing"):
            expected = {"cancel": "cancelled", "expire": "expired", "empty": "no-anchors", "missing": "missing-page"}
            self.assertEqual(status["pspkgStatus"], expected[mode])
            self.assertEqual(call("/downloads"), [])
            if mode == "expire":
                with self.assertRaises(HTTPError) as rejected:
                    call("/browser", {"action": "pspkg-download", "releaseId": release["id"],
                                      "linkId": "1", "storageId": "desktop"})
                self.assertEqual(rejected.exception.code, 409)
                rejected.exception.close()
            return
        self.assertEqual(status["pspkgStatus"], "partial")
        choices = status["pspkgLinks"]
        if mode.startswith("patches-"):
            expected = ([("2", "PPSA04029", "EUR", "02.500.200"),
                         ("3", "PPSA03974", "USA", "02.310"),
                         ("1", "PPSA03974", "USA", "02.120.000"),
                         ("4", "PPSA03974", "USA", "")]
                        if mode == "patches-ps5" else
                        [("2", "CUSA16579", "EUR", "01.61"),
                         ("1", "CUSA16579", "EUR", "01.09"),
                         ("3", "CUSA16579", "EUR", "")])
            self.assertEqual([(link["id"], link["titleId"], link["region"], link["version"]) for link in choices],
                             expected)
            self.assertEqual({link["gameName"] for link in choices}, {"Cyberpunk 2077"})
            self.assertEqual(call("/downloads"), [])
            return
        if mode == "unavailable":
            self.assertEqual([link["number"] for link in choices], [1, 4, 5, 6])
            self.assertEqual([link["number"] for link in choices if not link["reason"]], [1])
            self.assertEqual(choices[-1]["reason"], "verify-required")
            self.assertEqual(call("/downloads"), [])
            return
        self.assertIn("unsafe-url", [link["reason"] for link in choices])
        gated = next(link for link in choices if link["reason"] == "verify-required")
        self.assertNotIn("sizeBytes", gated)
        self.assertNotIn("hasArchivePassword", gated)
        edition = next(link for link in choices if link["reason"] == "unsupported-format")
        self.assertEqual((edition["group"], edition["sizeBytes"], edition["sizeExact"],
                          edition["hasArchivePassword"]), ("Base Game", 100_290_000_000, False, True))
        self.assertNotIn("fixture & password", json.dumps(choices))
        self.assertNotIn("download.php", json.dumps(choices))
        available = [link for link in choices if not link["reason"]]
        self.assertEqual(len(available), 2)
        if mode == "metadata":
            link = next(link for link in available if link["providerHost"] == "vikingfile.com")
            self.assertEqual((link["filename"], link["version"], link["sizeBytes"], link["sizeExact"]),
                             ("02.120 PPSA04029-[DLPSGAME.COM].rar", "02.120", 199_550_000_000, False))
            self.assertTrue(link["torboxAvailable"])
            self.assertEqual(call("/downloads"), [])
            return
        for choice in available:
            self.assertEqual((choice["filename"], choice["sizeBytes"], choice["sizeExact"]),
                             ("file.pkg", len(FILE), True))
        link = available[0 if mode == "viking" else 1]
        self.assertEqual((link["titleId"], link["version"], link["region"], link["format"]),
                         ("PPSA04029", "02.120", "EUR", "PKG"))
        self.assertEqual(link.get("torboxAvailable"), mode == "supported")
        self.assertEqual(bool(link.get("torboxCached")), mode == "supported")
        if mode == "supported":
            self.assertEqual(link["contentKind"], "addon")
        call("/browser", {"action": "pspkg-download", "releaseId": release["id"],
                          "linkId": link["optionId"], "storageId": "desktop", "delivery": "torbox"})
        browser = wait_for(lambda: value if not (value := call("/browser"))["active"] else None)
        self.assertEqual(browser["state"], "queued", browser)
        job = wait_for(lambda: next((j for j in call("/downloads") if
                                     j["status"] in ("complete", "error")), None))
        self.assertEqual(job["status"], "complete", job)
        self.assertEqual(job["releaseId"], link["optionId"])
        self.assertEqual(job["delivery"], "torbox" if mode == "supported" else "direct")
        self.assertEqual((drive / "homebrew" / job["filename"]).read_bytes(), FILE)

    def test_pspkg_labels_exact_regions_and_sorts_matched_versions(self):
        for platform, title_ids in (("ps5", ["PPSA03974", "PPSA04029"]), ("ps4", ["CUSA16579"])):
            with self.subTest(platform=platform):
                calls = self.run_download([], pspkg="patches-" + platform)
                for title_id in title_ids:
                    self.assertEqual(calls.count("search:" + title_id), 1)
                    self.assertEqual(calls.count("patches:" + title_id), 1)

    def test_pspkg_uses_resolved_provider_coverage_for_both_routes(self):
        hosts = [{"domains": ["buzzheavier.com"], "status": True}]
        direct = self.run_download(hosts, pspkg="viking")
        self.assertNotIn("create", direct)
        self.assertNotIn("list", direct)
        covered = self.run_download(hosts, pspkg="supported")
        self.assertIn("list", covered)
        self.assertIn("create", covered)
        self.assertIn("/torbox-file", covered)

    def test_pspkg_handoff_cancellation_expiry_and_landing_states(self):
        for mode in ("cancel", "expire", "empty", "missing"):
            with self.subTest(mode=mode):
                self.run_download([], pspkg=mode)

    def test_pspkg_reads_resolved_provider_page_without_downloading(self):
        calls = self.run_download([{"domains": ["vikingfile.com"], "status": True}], pspkg="metadata")
        self.assertEqual(calls.count(VIKING_PAGE), 1)
        self.assertNotIn("create", calls)
        self.assertNotIn("/original", calls)

    def test_pspkg_resolves_public_game_and_dlc_without_verification(self):
        self.run_download([{"domains": ["gofile.io"], "status": True}], pspkg="public")

    def test_pspkg_accepts_gta_vi_browser_handoffs_without_downloading(self):
        calls = self.run_download([{"domains": ["vikingfile.com"], "status": True}], pspkg="pages")
        for path in (VIKING_PAGE, SECOND_PAGE, FILE_REDIRECT):
            self.assertEqual(calls.count(path), 1)
        self.assertNotIn("/original", calls)
        self.assertNotIn("create", calls)

    def test_pspkg_fetch_reuses_verification_for_metadata_only(self):
        calls = self.run_download([{"domains": ["vikingfile.com"], "status": True}], pspkg="verified")
        self.assertEqual([call for call in calls if call.startswith("resolve:")],
                         ["resolve:" + link for link in (*GTA_HANDOFFS, DIRECT_HANDOFF)])
        self.assertIn(VIKING_PAGE, calls)
        self.assertNotIn("/original", calls)
        self.assertNotIn("create", calls)

    def test_pspkg_omits_unavailable_files_from_initial_and_reported_links(self):
        calls = self.run_download([], pspkg="unavailable")
        self.assertIn(ARCHIVE_FILE, calls)
        self.assertIn(SECOND_PAGE, calls)
        self.run_download([{"domains": ["vikingfile.com"], "status": True}], pspkg="pages-missing")

    def test_archive_file_availability_is_checked_again_after_sign_in(self):
        for status in (401, 403):
            with self.subTest(status=status):
                self.run_download([{"domains": ["archive.org"], "status": True}], archive_availability=status)

    def check_download(self, port, fixture, original_url, cached, explicit, drive, interrupt):
        token = ""

        def call(path, body=None, method=None):
            headers = {"Content-Type": "application/json"}
            if token:
                headers["Authorization"] = "Bearer " + token
            data = None if body is None else json.dumps(body).encode()
            with urlopen(Request(f"http://127.0.0.1:{port}/api/v1{path}", data, headers, method=method),
                         timeout=15 if path == "/catalog" else 3) as reply:
                return json.load(reply)

        def connect():
            try:
                return call("/session")["token"]
            except URLError:
                return None

        token = wait_for(connect, timeout=30)
        if fixture.browser:
            for path, method, body, code in (
                ("/sources", "POST", {"enabled": [], "noticeVersion": 1, "acknowledged": True}, 405),
                ("/remote-sources", "POST", {"url": fixture.base + "/catalogue.json"}, 404),
                ("/remote-sources/dlps", "PATCH", {"enabled": False}, 405),
                ("/remote-sources/dlps", "DELETE", None, 405),
            ):
                with self.subTest(path=path, method=method):
                    with self.assertRaises(HTTPError) as rejected:
                        call(path, body, method)
                    self.assertEqual(rejected.exception.code, code)
                    rejected.exception.close()
        title = "Provider page fixture" if fixture.browser else "Orbit local test file"
        release = wait_for(lambda: next((r for r in call("/catalog") if r["title"] == title), None))
        if fixture.archive_availability:
            metadata_url = "/community-metadata?ids=" + release["id"]
            call("/debrid", {"action": "connect", "apiKey": "orbit-test-fixture-key"})
            wait_for(lambda: call("/debrid")["connected"])

            def checked_metadata():
                result = call(metadata_url)
                return result["files"][0] if not result["pending"] else None

            self.assertEqual(wait_for(checked_metadata)["status"], "archive-login-required")
            self.assertTrue(all(r["id"] != release["id"] for r in call("/catalog")))
            account = call("/archive-account", {"action": "sign-in", "email": "fixture@example.com", "password": "fixture"})
            self.assertTrue(account["signedIn"])
            metadata = wait_for(checked_metadata)
            self.assertEqual(metadata["status"], "found")
            self.assertEqual(metadata["torboxHosts"], [])
            self.assertTrue(any(r["id"] == release["id"] for r in call("/catalog")))
            self.assertFalse(call("/archive-account", {"action": "sign-out"})["signedIn"])
            self.assertTrue(all(r["id"] != release["id"] for r in call("/catalog")))
            self.assertEqual(wait_for(checked_metadata)["status"], "archive-login-required")
            self.assertEqual(fixture.cache_queries, [])
            return
        if fixture.browser:
            self.assertGreater(call("/system")["remoteGeneration"], 1)
        if fixture.mirrors:
            self.assertEqual(release["mirrorCount"], 2)
            primary = int(release["provider"].removeprefix("Mirror "))
            fixture.dead_mirror = f"/mirror-{primary}.pkg"
            original_url = fixture.base + f"/mirror-{3 - primary}.pkg"
        elif fixture.browser:
            original_url = fixture.base + "/provider"
        if fixture.key != "missing":
            call("/debrid", {"action": "connect", "apiKey": "orbit-test-fixture-key"})
            if fixture.key == "invalid":
                wait_for(lambda: not call("/debrid")["busy"])
                self.assertFalse(call("/debrid")["connected"])
            else:
                wait_for(lambda: call("/debrid")["connected"])
        if cached or fixture.create:
            item = {
                "id": 2, "original_url": original_url,
                "download_present": True, "download_finished": True,
                "files": [{"id": 0, "short_name": "provider.pkg" if fixture.browser else release["filename"],
                           "size": len(FILE)}],
            }
            if fixture.create:
                fixture.new_item = item
                if fixture.create == "previously-failed":
                    fixture.downloads = [dict(item, id=1, download_state="failed", error="upstream failed")]
            else:
                fixture.downloads = [item]
                if fixture.paged_account:
                    others = [dict(item, id=i + 10, original_url=f"{fixture.base}/other/{i}",
                                   files=[{"name": "x" * 1024}]) for i in range(1100)]
                    fixture.downloads = others + [item]
        if fixture.check_cache:
            def metadata_done():
                result = call("/community-metadata?ids=" + release["id"])
                return result["files"][0] if not result["pending"] else None

            row = wait_for(metadata_done)
            accepted_cache = cached and not fixture.enforce_minimum and fixture.cache_issue in (None, "throttled")
            self.assertEqual(bool(row.get("torboxCached")), accepted_cache)
            self.assertEqual(row.get("torboxSizeBytes"), len(FILE) if accepted_cache else None)
            self.assertNotIn("create", fixture.calls)
            self.assertNotIn("/torbox-file", fixture.calls)
            if any(h["status"] for h in fixture.hosters):
                digest = hashlib.md5(original_url.encode()).hexdigest()
                query = {"format": ["object"], "list_files": ["true"], "hash": [digest]}
                self.assertEqual(fixture.cache_queries, [query] * (2 if fixture.cache_issue == "throttled" else 1))
            else:
                self.assertEqual(fixture.cache_queries, [])
            if fixture.original_fails:
                self.assertEqual(row["status"], "missing")
        download = {"releaseId": release["id"], "storageId": "desktop"}
        if fixture.enforce_minimum and fixture.check_cache and fixture.original_fails:
            with self.assertRaises(HTTPError) as failure:
                call("/downloads", dict(download, delivery="torbox"))
            self.assertEqual(failure.exception.code, 409)
            self.assertEqual(call("/downloads"), [])
            return
        if explicit == "browser":
            call("/browser", dict(download, action="start", returnTarget="browser"))
            job_id = wait_for(lambda: call("/browser")["jobId"])
        else:
            if explicit:
                download["delivery"] = explicit
            job_id = call("/downloads", download)["id"]

        terminal = {"complete", "error", "cancelled"}
        if interrupt:
            wait_for(lambda: fixture.polls == 1 and call("/downloads")[0]["status"] == "queued")
            phase = call("/downloads")[0]["deliveryPhase"]
            self.assertEqual(phase, "Waiting to retry…" if fixture.rejection else "Processing on TorBox")
            if interrupt == "disconnect":
                call("/debrid", {"action": "disconnect"})
                terminal.add("paused")
            elif interrupt == "disable":
                call("/sources", {"enabled": [], "acknowledged": True, "noticeVersion": sources["noticeVersion"]})
                terminal.add("paused")
            else:
                call(f"/downloads/{job_id}/cancel", {})

        def finished():
            job, = call("/downloads")
            self.assertEqual(job["id"], job_id)
            return job if job["status"] in terminal else None

        if fixture.create == "queued":
            wait_for(lambda: "queue" in fixture.calls and call("/downloads")[0]["deliveryPhase"] == "Processing on TorBox")
        job = wait_for(finished, timeout=35 if fixture.create == "queued" else 15)
        if interrupt:
            self.assertEqual(job["status"], "cancelled" if interrupt == "cancel" else "paused")
            self.assertEqual(fixture.calls, ["list", "create"] if fixture.rejection else ["list"])
            return
        uses_torbox = (cached or fixture.create) and not fixture.truncate and "/torbox-file" in fixture.calls
        self.assertEqual(job["delivery"], "torbox" if uses_torbox else "direct")
        self.assertEqual(job["status"], "error" if fixture.original_fails and not uses_torbox else "complete", job)
        if job["status"] == "complete":
            self.assertEqual((drive / "homebrew" / job["filename"]).read_bytes(), FILE)

    def test_default_tries_supported_hosts_first(self):
        hosters = [{"domains": ["127.0.0.1"], "status": True}]
        calls = self.run_download(hosters, cached=True)
        self.assertEqual(calls[0], "list")
        self.assertIn("/torbox-file", calls)
        self.assertNotIn("/original", calls)

    def test_web_cache_checks_exact_url_and_keeps_cached_missing_source_downloadable(self):
        for up, cached, missing in ((True, True, True), (True, False, False), (False, False, False)):
            with self.subTest(up=up, cached=cached, missing=missing):
                self.run_download([{"domains": ["127.0.0.1"], "status": up}], browser=True,
                                  cached=cached, original_fails=missing, check_cache=True)

    def test_small_torbox_file_uses_direct_even_when_torbox_is_requested(self):
        hosters = [{"domains": ["127.0.0.1"], "status": True}]
        for check_cache in (True, False):
            with self.subTest(check_cache=check_cache):
                calls = self.run_download(hosters, browser=True, cached=True, check_cache=check_cache,
                                          explicit="torbox", enforce_minimum=True)
                self.assertNotIn("/torbox-file", calls)
                self.assertNotIn("create", calls)
                self.assertEqual("list" in calls, not check_cache)
                self.assertIn("/original", calls)

    def test_small_torbox_cache_cannot_replace_a_missing_provider(self):
        calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}], browser=True, cached=True,
                                  original_fails=True, check_cache=True, enforce_minimum=True)
        self.assertNotIn("list", calls)
        self.assertNotIn("create", calls)
        self.assertNotIn("/torbox-file", calls)

    def test_ready_account_item_supplies_size_after_cache_miss(self):
        calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}], browser=True,
                                  cached=True, original_fails=True, check_cache=True, account_only=True)
        self.assertEqual(calls.count("metadata-list"), 1)
        self.assertIn("/torbox-file", calls)

    def test_account_item_beyond_first_thousand_supplies_metadata_and_download(self):
        calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}], browser=True,
                                  cached=True, original_fails=True, check_cache=True, account_only=True,
                                  paged_account=True)
        self.assertGreaterEqual(calls.count("page:0"), 2)
        self.assertIn("/torbox-file", calls)
        self.assertNotIn("create", calls)

    def test_cache_throttle_retries_and_mismatched_files_are_ignored(self):
        for issue in ("throttled", "wrong-size", "wrong-name", "unsupported"):
            with self.subTest(issue=issue):
                self.run_download([{"domains": ["127.0.0.1"], "status": True}], browser=True,
                                  cached=True, check_cache=True, cache_issue=issue)

    def test_processing_is_polled_before_using_the_cached_file(self):
        calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}],
                                  cached=True, processing="ready")
        self.assertEqual(calls[:3], ["list", "list", "/torbox-file"])
        self.assertNotIn("/original", calls)
        self.assertNotIn("create", calls)

    def test_processing_failure_falls_back_to_the_original(self):
        calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}],
                                  cached=True, processing="failed")
        self.assertEqual(calls[:3], ["list", "list", "/original"])
        self.assertNotIn("/torbox-file", calls)

    def test_create_from_empty_account_polls_until_ready_or_failed(self):
        hosters = [{"domains": ["127.0.0.1"], "status": True}]
        for state, route in (("ready", "/torbox-file"), ("failed", "/original")):
            with self.subTest(state=state):
                calls = self.run_download(hosters, create="empty-account", processing=state)
                self.assertEqual(calls[:5], ["list", "create", "list", "list", route])
                self.assertEqual(calls.count("create"), 1)

    def test_duplicate_or_lost_create_response_reconciles_without_resubmitting(self):
        for reply in ("duplicate", "lost-response"):
            with self.subTest(reply=reply):
                calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}],
                                          create="empty-account", rejection=reply)
                self.assertEqual(calls[:4], ["list", "create", "list", "/torbox-file"])
                self.assertEqual(calls.count("create"), 1)

    def test_created_id_can_take_time_to_appear(self):
        calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}], create="delayed-listing")
        self.assertEqual(calls[:5], ["list", "create", "list", "list", "/torbox-file"])

    def test_already_queued_uses_queue_hash_until_download_gets_its_web_id(self):
        calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}], create="queued")
        self.assertEqual(calls.count("create"), 1)
        self.assertIn("queue", calls)
        self.assertIn("/torbox-file", calls)

    def test_previous_failed_item_allows_new_create(self):
        calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}], create="previously-failed")
        self.assertEqual(calls[:4], ["list", "create", "list", "/torbox-file"])

    def test_rejection_with_retry_header_uses_original(self):
        for code in ("ITEM_NOT_ALLOWED", "MONTHLY_LIMIT", "UNKNOWN_ERROR"):
            with self.subTest(code=code):
                calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}], rejection=code)
                self.assertEqual(calls[:3], ["list", "create", "/original"])

    def test_request_throttle_waits_in_the_queue(self):
        for code in ("RATE_LIMIT_EXCEEDED", "AUTH_UNAVAILABLE"):
            with self.subTest(code=code):
                self.run_download([{"domains": ["127.0.0.1"], "status": True}], rejection=code,
                                  interrupt="cancel")

    def test_torbox_missing_falls_back_and_both_missing_terminates(self):
        hosters = [{"domains": ["127.0.0.1"], "status": True}]
        for provider_missing in (False, True):
            with self.subTest(provider_missing=provider_missing):
                calls = self.run_download(hosters, rejection="missing", original_fails=provider_missing, browser=True)
                self.assertEqual(calls[:3], ["list", "create", "/provider"])
                self.assertEqual(calls.count("list"), 1)
                self.assertEqual(calls.count("create"), 1)
                if provider_missing:
                    self.assertEqual(calls.count("/provider"), 1)
                    self.assertNotIn("/original", calls)
                else:
                    self.assertIn("/original", calls)

    def test_direct_missing_uses_torbox_cache_from_file_and_provider_page(self):
        hosters = [{"domains": ["127.0.0.1"], "status": True}]
        for browser, delivery in ((False, "direct"), (True, "direct"), (True, "browser")):
            with self.subTest(browser=browser, delivery=delivery):
                calls = self.run_download(hosters, explicit=delivery, cached=True, original_fails=True, browser=browser)
                self.assertEqual(calls[0], "/provider" if browser else "/original")
                self.assertEqual(calls.count("list"), 1)
                self.assertIn("/torbox-file", calls)
                self.assertNotIn("create", calls)

    def test_indeterminate_torbox_response_allows_one_cache_recheck(self):
        calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}],
                                  cached=True, transient=True, original_fails=True, browser=True)
        self.assertEqual(calls[:4], ["list", "/provider", "list", "/torbox-file"])
        self.assertNotIn("create", calls)

    def test_indeterminate_torbox_response_can_recover_an_item_still_processing(self):
        calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}],
                                  cached=True, transient=True, processing="ready", original_fails=True, browser=True)
        self.assertEqual(calls[:5], ["list", "/provider", "list", "list", "/torbox-file"])
        self.assertNotIn("create", calls)

    def test_dead_primary_mirror_keeps_torbox_first_for_the_remaining_mirror(self):
        calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}],
                                  mirrors=True, cached=True, rejection="missing")
        attempted_mirror = calls[2]
        self.assertIn(attempted_mirror, ("/mirror-1.pkg", "/mirror-2.pkg"))
        self.assertEqual(calls[:6], ["list", "create", attempted_mirror, attempted_mirror, "list", "/torbox-file"])
        self.assertEqual(calls.count("create"), 1)

    def test_missing_and_rejected_keys_skip_torbox(self):
        for key in ("missing", "invalid"):
            with self.subTest(key=key):
                calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}], key=key)
                self.assertEqual(set(calls), {"/original"})

    def test_waiting_is_interruptible(self):
        hosters = [{"domains": ["127.0.0.1"], "status": True}]
        for interrupt in ("cancel", "disconnect"):
            with self.subTest(interrupt=interrupt):
                self.run_download(hosters, cached=True, processing="hold", interrupt=interrupt)

    def test_unsupported_and_offline_hosts_skip_torbox(self):
        for domains, status in ((["example.org"], True), (["127.0.0.1"], False)):
            with self.subTest(domains=domains, status=status):
                calls = self.run_download([{"domains": domains, "status": status}], explicit="torbox")
                self.assertTrue(calls)
                self.assertEqual(set(calls), {"/original"})

    def test_rejected_torbox_link_uses_original_even_if_original_fails(self):
        hosters = [{"domains": ["127.0.0.1"], "status": True}]
        for original_fails in (False, True):
            with self.subTest(original_fails=original_fails):
                calls = self.run_download(hosters, original_fails=original_fails)
                self.assertEqual(calls[:3], ["list", "create", "/original"])

    def test_torbox_partial_restarts_from_original(self):
        calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}],
                                  cached=True, truncate=True)
        self.assertEqual(calls[:4], ["list", "/torbox-file", "/torbox-file", "/original"])

    def test_torbox_rejection_resolves_the_original_provider_page(self):
        calls = self.run_download([{"domains": ["127.0.0.1"], "status": True}], browser=True)
        self.assertEqual(calls[:3], ["list", "create", "/provider"])
        self.assertIn("/original", calls)


if __name__ == "__main__":
    unittest.main()
