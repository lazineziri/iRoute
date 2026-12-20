import subprocess
import sys
from pathlib import Path
import unittest

from registry_state import state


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

    def test_command_line_reports_errors_and_exits_non_zero(self):
        script = Path(__file__).with_name("registry_state.py")
        result = subprocess.run(
            [sys.executable, script, "pypi", "iroute", "0.1.0"], capture_output=True, text=True,
        )
        self.assertEqual((result.returncode, result.stdout), (1, ""))
        self.assertEqual(result.stderr, "registry: Unknown registry pypi\n")


if __name__ == "__main__":
    unittest.main()
