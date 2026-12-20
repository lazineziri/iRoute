#!/usr/bin/env python3
"""Report whether a registry already holds a package version.

Prints one of:
  published     this version of the package is on the registry
  new-version   the package is there, this version is not
  new-package   the registry does not know the package

Any other answer from the registry is an error, so a release never mistakes
an outage, a rate limit, or a redirect for "nothing published yet". Names and
versions are checked before they become part of a URL.
"""

import re
import sys
import urllib.error
import urllib.parse
import urllib.request


USER_AGENT = "iroute-release-workflow"
VERSION = re.compile(r"\d+\.\d+\.\d+(-[0-9A-Za-z]+(\.[0-9A-Za-z]+)*)?")
REGISTRIES = {
    "npm": (
        "https://registry.npmjs.org/",
        re.compile(r"(@[a-z0-9][a-z0-9._-]*/)?[a-z0-9][a-z0-9._-]*"),
    ),
    "crates": (
        "https://crates.io/api/v1/crates/",
        re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]*"),
    ),
}


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def fetch_status(url):
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with OPENER.open(request, timeout=30) as response:
            return response.status
    except urllib.error.HTTPError as error:
        return error.code


def exists(url, registry, fetch):
    status = fetch(url)
    if status not in (200, 404):
        raise ValueError(f"Unexpected status {status} from {registry}")
    return status == 200


def state(registry, name, version, fetch=fetch_status):
    if registry not in REGISTRIES:
        raise ValueError(f"Unknown registry {registry}")
    base, valid_name = REGISTRIES[registry]
    if not valid_name.fullmatch(name):
        raise ValueError(f"Invalid package name {name!r}")
    if not VERSION.fullmatch(version):
        raise ValueError(f"Invalid version {version!r}")
    package = base + urllib.parse.quote(name, safe="@")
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
