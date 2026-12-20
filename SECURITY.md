# Security policy

Security reports are handled privately. Do not disclose a suspected
vulnerability in a public issue, pull request, discussion, evaluation fixture,
or chat transcript.

## Reporting a vulnerability

Use the repository's **Security** tab and select **Report a vulnerability** to
open a private GitHub security advisory. This is the canonical reporting
channel and does not require a public issue.

Include, when available:

- the output of `iroute version`, or the commit;
- operating system, architecture, and how iRoute was installed;
- impact and what an attacker needs to control;
- minimal reproduction steps;
- whether approvals, path policy, the sandbox, credentials, stored state, or
  content sent to a remote provider are involved;
- suggested mitigation, without including real credentials or private data.

If private advisories are unavailable on a downstream mirror, contact that
mirror's owner privately. Do not use community conduct-reporting channels for a
technical vulnerability.

## What to expect

Maintainers will acknowledge a complete report as capacity permits, validate
the impact privately, coordinate a fix and advisory, and credit the reporter if
requested and appropriate. This community project does not promise a
security-response or remediation SLA. Please allow maintainers to publish a
fix before public disclosure; coordinated timelines will reflect severity and
exploitability.

## Supported versions

| Version | Security fixes |
|---|---|
| Rust CLI, current default branch | Pre-release; best-effort fixes |
| .NET runtime prereleases `0.1.0-alpha.1` to `0.1.0-alpha.4` | Not supported |
| Other untagged or modified builds | Not supported |

The Rust CLI has no tagged release yet. Once one exists, only the latest
tagged release receives security fixes until a stable release. Upgrading may
require following the procedure in [RELEASE.md](RELEASE.md).

## Security boundary

iRoute is a local command-line tool. It does not intentionally send a goal,
input, or source excerpt to a remote provider unless that run is authorized
with `--allow-remote`. API keys and sign-in sessions are kept in the operating
system's credential store, and configuration output redacts credential
references. Applying a patch, running a sandboxed command, and exporting a
verified diff each require approval in the terminal. Sandboxed commands run in
a user-pinned local Docker image with networking disabled, a read-only root
and source mount, and a non-root user.

The following are generally in scope:

- sending project content to a remote provider without `--allow-remote`, or
  to any provider under the strict local-only profile;
- bypassing a patch, test, or export approval;
- writing outside the approved write scope or outside the project;
- reading protected paths, symlink targets, or credential-marked files into
  model context, reports, or the journal;
- escaping the sandbox, or reaching the network, the host workspace, provider
  credentials, or the Docker socket from inside it;
- disclosing credentials through output, logs, reports, artifacts, or state;
- accepting a tampered report, checkpoint, reuse entry, or release bundle as
  verified;
- reusing reports or state across projects;
- injection, unsafe deserialization, or denial of service that crosses one of
  the boundaries above.

The following are generally out of scope unless they demonstrate a concrete
security boundary failure:

- behavior of a Docker image, language server, or model endpoint the user
  chose to trust;
- an attacker who already controls the user's account or project files;
- quality or accuracy of model output;
- unavailable third-party providers;
- vulnerabilities only in unsupported versions;
- automated scan output without a reproducible impact.

## Safe research

Use only systems and data you own or have explicit permission to test. Avoid
privacy violations, service disruption, and persistence beyond the minimum
needed for validation. Stop if testing reaches real secrets or another
person's data. Good-faith research consistent with this policy will not be
intentionally pursued by the project as an abuse report.

Never commit model keys, provider credentials, personal data, `.iroute` state,
private advisories, or unredacted evaluation fixtures.
