#!/usr/bin/env python3
"""Report whether a registry already holds a package version.

Prints one of:
  published     this version of the package is on the registry
  new-version   the package is there, this version is not
  new-package   the registry does not know the package

Any other answer from the registry is an error, so a release never mistakes
an outage or a rate limit for "nothing published yet".
"""

import sys
import urllib.error
import urllib.request


USER_AGENT = "iroute-release-workflow"
PACKAGE_URLS = {
    "npm": lambda name: "https://registry.npmjs.org/" + name.replace("/", "%2F"),
    "crates": lambda name: "https://crates.io/api/v1/crates/" + name,
}


def fetch_status(url):
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return response.status
    except urllib.error.HTTPError as error:
        return error.code


def exists(url, registry, fetch):
    status = fetch(url)
    if status not in (200, 404):
        raise ValueError(f"Unexpected status {status} from {registry}")
    return status == 200


def state(registry, name, version, fetch=fetch_status):
    if registry not in PACKAGE_URLS:
        raise ValueError(f"Unknown registry {registry}")
    package = PACKAGE_URLS[registry](name)
    if not exists(package, registry, fetch):
        return "new-package"
    if exists(f"{package}/{version}", registry, fetch):
        return "published"
    return "new-version"


def main():
    if len(sys.argv) != 4:
        sys.exit("usage: registry_state.py <npm|crates> <name> <version>")
    try:
        print(state(*sys.argv[1:]))
    except (OSError, ValueError) as error:
        sys.exit(f"registry: {error}")


if __name__ == "__main__":
    main()
