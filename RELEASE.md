# iRoute release guide

## Build a native package

Run the release script from the Rust workspace with Python 3.10 or newer, the
Rust toolchain and the platform's native build tools.

```console
python3 scripts/release.py build --offline --check-reproducible
```

Prime the Cargo cache with `cargo fetch --locked` or omit `--offline` to let
Cargo fetch dependencies during the build. The script builds for the compiler's
host target. Use a separate build host for each target.

Each bundle under `dist/iroute-<version>-<target>/` contains the archive and
`SHA256SUMS`. The archive includes the executable, this guide, and a manifest
with source, lockfile, and binary hashes and the exact Rust and Cargo versions.
The source snapshot includes the Cargo workspace manifests, lockfile, crates,
and this guide. `--check-reproducible` checks both the binary and the archive
across two fresh builds on the same host. To repeat the check, use the same
source, compiler, native SDK, dependencies, and build environment.

For a distribution bundle, use `--signing-key <full-fingerprint>` with the
publisher's OpenPGP key to sign `SHA256SUMS`. The detached signature is
`SHA256SUMS.asc`. Platform code signing and macOS notarization require
separate release steps. Run native tests and verify the installed binary on
each supported target before distribution.

For macOS upgrades, sign successive releases with the same Developer ID
identity and code-signing identifier. Check whether the replacement
satisfies the previous release's designated requirement and test reuse of
an existing ChatGPT Keychain entry before distribution. An ad hoc signature
identifies a particular build, so a rebuild can require another Keychain
approval. [Apple code signing requirements](https://developer.apple.com/documentation/technotes/tn3127-inside-code-signing-requirements/)

## Verify and install

From the workspace, verify a local bundle before extracting it. For a
distribution bundle, import the publisher's public key and obtain its
fingerprint through a trusted channel. Pass that fingerprint with
`--trusted-key <full-fingerprint>` to require a valid publisher signature.
Checksum-only verification checks file integrity.

```console
python3 scripts/release.py verify /path/to/iroute-<version>-<target>
```

On macOS or Linux, unpack the verified archive into a fresh directory. Install
the binary for your user and ensure `$HOME/.local/bin` is on your shell's PATH.

```sh
tar -xzf /path/to/iroute-<version>-<target>.tar.gz
mkdir -p "$HOME/.local/bin"
install -m 0755 iroute "$HOME/.local/bin/iroute"
"$HOME/.local/bin/iroute" version
```

For a verified Windows package, unpack the archive into a fresh directory,
copy `iroute.exe` into a directory on your user PATH, and run `iroute version`
in a new terminal.

Open a terminal in an existing project folder and run `iroute init` followed
by `iroute setup --check`. For an initialized project, run the setup check
directly.

## Publish a release

A release is one signed tag. The `release` workflow builds a bundle for each
supported target, wraps the bundles for npm and PyPI, installs both packages
on every target, and then publishes to crates.io, npm, PyPI, and GitHub
Releases. The tag must be annotated, carry a signature that GitHub verifies,
sit on the default branch, and match the workspace version in `Cargo.toml`.

1. Set the version in `Cargo.toml`: the workspace version and the four
   internal dependency pins, which are exact (`=<version>`) because the
   internal crates make no compatibility promise to each other. Update
   `Cargo.lock` and `CHANGELOG.md`, and merge that change into the default
   branch.
2. Tag the merged commit and push the tag.

   ```console
   git tag -s v<version> -m "iRoute <version>"
   git push origin v<version>
   ```

3. The run publishes the GitHub release first, with the four archives and
   one `SHA256SUMS`. It then asks for the `pypi`, `npm`, and `crates`
   deployments. Approve them.
4. Install from each registry.

A prerelease version such as `0.2.0-rc.1` publishes as `0.2.0rc1` on PyPI and
under the `next` tag on npm.

### Finish a failed release

A published version cannot be replaced, and the tag does not move.

First use **Re-run failed jobs** on the original run. It publishes the files
that run already built, so every registry gets the same bytes. Those files
are kept for seven days.

If the workflow itself needs a correction, or the files have expired, correct
it on the default branch and run the `release` workflow by hand from the
default branch, with the version and the registry that still needs it, or
`all`. A manual run from any other branch is refused. This run builds again.
Its files must match the `SHA256SUMS` on the GitHub release, or it stops
before publishing anything; a build environment that has changed since the
first run can cause that, and the way out is a new version. Each job skips
what its registry already holds, so a rerun publishes only what is missing.
`verify-only` repeats the tag checks, build, packaging, and install tests
without publishing.

### First release of a new package

crates.io requires the first version of a crate to be published by hand, and
npm configures a trusted publisher on the settings page of a package that
already exists. The first release therefore has these one-time steps. Later
releases need none of them.

1. **PyPI, before pushing the tag.** On the `iroute` project, add a trusted
   publisher with owner `lazineziri`, repository `iRoute`, workflow
   `release.yml`, and environment `pypi`. Also yank `0.1.0a2` and `0.1.0a3`,
   the retired Python client. While they are available, `pip install iroute`
   falls back to them on a platform that has no wheel, instead of reporting
   that there is nothing to install.
2. **Push the tag** as described above. The GitHub release and PyPI are
   published. The npm and crates.io jobs end with a notice instead.
3. **npm.** Download the `packages` artifact from that run and publish its
   tarball while signed in to npm.

   ```console
   npm publish iroute-dev-cli-<version>.tgz --access public
   ```

   On the package's settings page, add a trusted publisher with the same
   owner, repository, and workflow, and environment `npm`.
4. **crates.io.** Create a token that may publish new crates and expires
   within a day. From a clean checkout of the tag, with the token in the
   `CARGO_REGISTRY_TOKEN` environment variable of your own shell:

   ```console
   docker run --rm -e CARGO_REGISTRY_TOKEN -v "$PWD":/work -w /work rust:1.100.0 cargo publish --workspace --locked
   ```

   Add a trusted publisher to each of `iroute-core`, `iroute-storage`,
   `iroute-providers`, `iroute-app`, and `iroute`, with the same owner,
   repository, and workflow, and environment `crates`. Then revoke the token.

Keep the token out of the repository and its settings.

The `pypi`, `npm`, and `crates` environments each require an approval before
their job runs. Keep that rule: it is what stands between a pushed tag and a
published package. Also set each environment's deployment branches and tags
to the default branch and `v*` tags. Only that setting can stop a run started
from another branch, because such a run uses that branch's copy of the
workflow.

## Upgrade, roll back or uninstall

1. Finish active runs and close iRoute sessions. Back up the current binary
   and the entire `.iroute` directory from each project you plan to open,
   including any SQLite sidecar files and report artifacts. Keep the backup
   private alongside your project backups.
2. Verify the replacement bundle and install it at the same path. From a
   project folder, run `iroute version` and `iroute setup --check`.
3. SQLite upgrades earlier supported Rust schemas in place when a command
   opens the state for writing. Schema 3 adds the reuse index. Completed
   schema 1 runs retain their canonical artifacts. An interrupted schema 1
   run requires a new attempt because its journal predates durable effect
   intents. For a .NET workspace, keep its state separately and initialize
   the Rust workspace in a folder with no existing iRoute state. The Rust
   migration path covers Rust workspace schemas.
4. To roll back, close iRoute and restore the previous binary and its matching
   project backup together. The upgraded directory may contain newer reports
   you want to keep. Preserve it before restoring the backup.
5. To uninstall, remove the binary you installed. Project configuration,
   artifacts, journals, and OS-stored credentials stay available. Use
   `iroute auth list` and `iroute auth logout <provider-id>` before removal
   if you also plan to clear provider credentials.

## Conditional integrations

- **Sign in with ChatGPT.** The macOS build implements browser consent,
  client registration, Keychain storage, refresh, and revocation for the
  locally hosted path. Browser sign-in and Keychain storage passed a live
  test with an eligible subscription. `iroute auth test chatgpt` received
  a completed streamed response from `gpt-6.2-sol`.
  On macOS, `iroute run --chatgpt-preview --allow-remote "goal"` generates a
  single verified report using the selected subscription. It limits wall
  time and response size locally and checks reported token usage before
  saving the result. Automatic subscription routing requires a server-side
  output limit, which the current preview omits.
  [OpenAI ChatGPT plan usage](https://developers.openai.com/siwc/token-sharing-open-source)
  [OpenAI preview limitations](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations)
- **Delegated Claude Code.** Disabled. Anthropic documents conditions for running the
  unmodified binary in a product, with authentication and billing directly
  between the user and their provider. Confirm those conditions for iRoute's
  exact local delegation flow. Use a user-owned API key or supported cloud
  provider when integrating through the Agent SDK. Before enabling, verify
  project access and tool permission enforcement, cancellation, output
  validation, and usage reporting. Keep any supported Claude account sign-in
  inside Anthropic's official flow.
  [Claude Code legal and compliance](https://code.claude.com/docs/en/legal-and-compliance)
  [Claude Code programmatic use](https://code.claude.com/docs/en/headless)
