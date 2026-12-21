## Problem and outcome

Describe the problem, the chosen boundary, and the observable result.

## Evidence

- [ ] Tests cover success and failure paths.
- [ ] Format, lint, and test commands from `CONTRIBUTING.md` pass, including the `coding` build when it is affected.
- [ ] Documentation and changelog are updated.

List the exact commands and material results.

## Change impact

- CLI contract (commands, flags, `--json` output, exit codes): none / additive / breaking
- Configuration or stored state: none / describe the schema change, upgrade, and rollback
- Security, approvals, and sandboxing: none / describe threat and negative tests
- Privacy and remote providers: none / describe what leaves the machine and when
- Cost, latency, token, or model/tool calls: none / attach evaluation evidence
- Platforms: none / describe macOS, Linux, and Windows impact

## Review checklist

- [ ] The crate boundaries in `CONTRIBUTING.md` are preserved.
- [ ] No credentials, customer data, private advisories, or unredacted traces are included.
- [ ] An issue is linked when required by `CONTRIBUTING.md`.
- [ ] The change is focused and has a safe rollback path.
