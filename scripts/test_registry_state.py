from http.server import BaseHTTPRequestHandler, HTTPServer
import subprocess
import sys
from pathlib import Path
import threading
import unittest

from registry_state import fetch_status, state


NPM = "https://registry.npmjs.org/@iroute-dev%2Fcli"
CRATE = "https://crates.io/api/v1/crates/iroute-core"


def fake(statuses):
    """A registry that answers only the listed URLs; any other request is a test failure."""
    def fetch(url):
        return statuses[url]
    return fetch


class RegistryStateTests(unittest.TestCase):
    def test_states(self):
        self.assertEqual(
            state("npm", "@iroute-dev/cli", "0.1.0", fake({NPM: 200, NPM + "/0.1.0": 200})),
            "published",
        )
        self.assertEqual(
            state("npm", "@iroute-dev/cli", "0.1.1", fake({NPM: 200, NPM + "/0.1.1": 404})),
            "new-version",
        )
        self.assertEqual(
            state("crates", "iroute-core", "0.1.0", fake({CRATE: 404})),
            "new-package",
        )

    def test_partial_publish_is_resumable(self):
        app = CRATE.replace("core", "app")
        statuses = {CRATE: 200, CRATE + "/0.1.1": 200, app: 200, app + "/0.1.1": 404}
        self.assertEqual(
            [state("crates", name, "0.1.1", fake(statuses)) for name in ("iroute-core", "iroute-app")],
            ["published", "new-version"],
        )

    def test_unexpected_status_or_network_failure_is_an_error(self):
        for status in (429, 500, 503, 301):
            with self.subTest(status=status):
                with self.assertRaisesRegex(ValueError, f"Unexpected status {status} from crates"):
                    state("crates", "iroute-core", "0.1.0", fake({CRATE: status}))
        with self.assertRaisesRegex(ValueError, "Unexpected status 500 from npm"):
            state("npm", "@iroute-dev/cli", "0.1.0", fake({NPM: 200, NPM + "/0.1.0": 500}))

        def down(url):
            raise OSError("unreachable")

        with self.assertRaises(OSError):
            state("crates", "iroute-core", "0.1.0", down)

    def test_unknown_registry(self):
        with self.assertRaisesRegex(ValueError, "Unknown registry pypi"):
            state("pypi", "iroute", "0.1.0", fake({}))

    def test_names_and_versions_that_could_alter_the_url_are_refused_before_any_request(self):
        for registry, name in (
            ("crates", "iroute/../other"),
            ("crates", "iroute?x=1"),
            ("crates", "iroute#core"),
            ("crates", ""),
            ("npm", "@iroute-dev/cli/extra"),
            ("npm", "@iroute-dev/../cli"),
            ("npm", "cli%2Fother"),
            ("npm", "@/cli"),
        ):
            with self.subTest(registry=registry, name=name):
                with self.assertRaisesRegex(ValueError, "Invalid package name"):
                    state(registry, name, "0.1.0", fake({}))
        for version in ("0.1.0/../0.0.1", "0.1.0?x=1", "0.1.0#a", "latest", "", "0.1", "0.1.0-"):
            with self.subTest(version=version):
                with self.assertRaisesRegex(ValueError, "Invalid version"):
                    state("crates", "iroute-core", version, fake({}))

    def test_prerelease_versions_are_accepted(self):
        url = CRATE + "/0.2.0-rc.1"
        self.assertEqual(state("crates", "iroute-core", "0.2.0-rc.1", fake({CRATE: 200, url: 200})), "published")

    def test_fetch_status_reports_a_redirect_instead_of_following_it(self):
        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path == "/moved":
                    self.send_response(302)
                    self.send_header("Location", "/found")
                else:
                    self.send_response(200)
                self.end_headers()

            def log_message(self, *args):
                pass

        server = HTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        base = f"http://127.0.0.1:{server.server_port}"
        self.assertEqual(fetch_status(base + "/found"), 200)
        self.assertEqual(fetch_status(base + "/moved"), 302)

    def test_command_line_reports_errors_and_exits_non_zero(self):
        script = Path(__file__).with_name("registry_state.py")
        result = subprocess.run(
            [sys.executable, script, "pypi", "iroute", "0.1.0"], capture_output=True, text=True,
        )
        self.assertEqual((result.returncode, result.stdout), (1, ""))
        self.assertEqual(result.stderr, "registry: Unknown registry pypi\n")


if __name__ == "__main__":
    unittest.main()
