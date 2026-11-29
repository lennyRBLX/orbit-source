"""Exercise catalogue, ShadowMount and bundled artwork through Orbit's HTTP API."""

import base64
import json
import os
import socket
import subprocess
import tempfile
import threading
import unittest
from http.server import ThreadingHTTPServer
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit
from urllib.request import Request, urlopen

from links_integration import Fixture
from torbox_routing_integration import BINARY, ROOT, wait_for


class IconFixture(Fixture):
    def do_GET(self):
        path = urlsplit(self.path).path
        if self.path.startswith("/api/v1/games/icon?"):
            self.server.icon_requests.append(self.path)
            self.reply(self.server.icon, headers=[("Content-Type", "image/png")])
        elif path in self.server.artwork:
            self.reply(self.server.artwork[path])
        else:
            self.reply(b"", 404)


class LibraryIcons(unittest.TestCase):
    def test_fallback_order(self):
        logo = (ROOT / "launcher/sce_sys/icon0.png").read_bytes()
        with tempfile.TemporaryDirectory() as temp, ThreadingHTTPServer(("127.0.0.1", 0), IconFixture) as provider:
            provider.games, provider.icon_requests, provider.artwork = [], [], {}
            provider.icon = base64.b64decode(
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGMQUDAAAACkAGE0Zn1yAAAAAElFTkSuQmCC")
            origin = f"http://127.0.0.1:{provider.server_port}"
            threading.Thread(target=provider.serve_forever, daemon=True).start()
            with socket.socket() as sock:
                sock.bind(("127.0.0.1", 0))
                port = sock.getsockname()[1]
            drive = Path(temp) / "drive"
            drive.mkdir()
            env = dict(os.environ, ORBIT_TEST_ART_ORIGIN=origin, ORBIT_TEST_LIBRARY_PORT=str(provider.server_port),
                       ORBIT_TEST_URL=origin + "/game.pkg", ORBIT_TEST_SIZE="1")
            orbit = subprocess.Popen([BINARY, "--port", str(port), "--storage", str(drive),
                                     "--state", str(Path(temp) / "state")], env=env, cwd=ROOT, stdout=subprocess.DEVNULL)
            headers = {}

            def get(path):
                with urlopen(Request(f"http://127.0.0.1:{port}" + path, headers=headers), timeout=15) as r:
                    return r.read() if r.status == 200 else None

            def session():
                try:
                    return json.loads(get("/api/v1/session"))["token"]
                except URLError:
                    return None

            try:
                headers["Authorization"] = "Bearer " + wait_for(session)
                catalogue = json.loads(get("/api/v1/catalog"))
                chosen = []
                for row in catalogue:
                    if (row["cover"].startswith("https://") and row["titleId"] and
                        all(row["gameId"] != r["gameId"] and row["titleId"] != r["titleId"] and
                            row["cover"] != r["cover"] for r in chosen)):
                        chosen.append(row)
                        if len(chosen) == 3:
                            break
                working, missing, broken = chosen
                for row in chosen:
                    tid = row["titleId"]
                    provider.games.append(dict(title_id=tid, title_name=row["title"], path="/data/game-" + tid,
                        runtime_path="", image_type="", platform="ps5", source_type="folder", installed=True,
                        mounted=False, source_available=True, icon_url=f"/api/v1/games/icon?title_id={tid}&v=1-abc"))
                provider.games.append(dict(provider.games[0], title_id="TEST00001", icon_url=""))
                provider.games.append(dict(provider.games[0], title_id="TEST00002",
                                           icon_url="/api/v1/games/icon?title_id=TEST00001"))
                # Refresh also covers a service that took its first inventory before the fixture was populated.
                def inventory():
                    with urlopen(Request(f"http://127.0.0.1:{port}/api/v1/library", data=b"{}",
                                         headers={**headers, "Content-Type": "application/json"})) as r:
                        games = json.load(r)["games"]
                        return {g["titleId"]: g for g in games} if len(games) == 5 else None
                games = wait_for(inventory)
                for row in chosen:
                    tid = row["titleId"]
                    self.assertRegex(games[tid]["icon"], rf"^/api/v1/art/{tid}/icon\?v=[0-9a-f]{{16}}$")
                for tid in ("TEST00001", "TEST00002"):
                    self.assertNotIn("icon", games[tid])
                    self.assertEqual(games[tid]["cover"], "/orbit.svg")

                def cover(row):
                    return f'/api/v1/art/{row["gameId"]}/cover'

                # All CDN requests go to this fixture. Give just the first game a catalogue image.
                path = urlsplit(working["cover"]).path
                provider.artwork[path] = b"\x89PNG\r\n\x1a\ncatalogue fixture"
                self.assertEqual(wait_for(lambda: get(cover(working))), provider.artwork[path])
                self.assertEqual(provider.icon_requests, [])
                self.assertEqual(wait_for(lambda: get(cover(missing))), provider.icon)
                self.assertEqual(get(games[missing["titleId"]]["icon"]), provider.icon)
                self.assertEqual(provider.icon_requests, [f'/api/v1/games/icon?title_id={missing["titleId"]}&size=cover'])
                provider.icon = b"unusable image"
                self.assertEqual(wait_for(lambda: get(cover(broken))), logo)
                with self.assertRaises(HTTPError) as absent:
                    get("/api/v1/art/FAKE99999/icon")
                self.assertEqual(absent.exception.code, 404)
                absent.exception.close()
            finally:
                orbit.terminate()
                orbit.wait(timeout=15)
                provider.shutdown()


if __name__ == "__main__":
    unittest.main()
