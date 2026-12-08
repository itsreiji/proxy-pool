# Security policy

## Supported versions

The latest `0.1.x` release receives security fixes. The project is pre-1.0;
older releases are upgraded rather than patched.

## Reporting a vulnerability

Do not open a public issue. Use GitHub's private vulnerability reporting:
the **Report a vulnerability** button under the repository's Security tab
(private advisories).

A useful report includes the affected version or commit, what an attacker
can do, reproduction steps or a proof of concept, and the relevant config
with credentials redacted. Never include real credentials or tokens;
replace them with placeholders.

## What to expect

- Acknowledgement within 7 days, best effort. This is a self-hosted project
  without a commercial SLA.
- A fix or mitigation plan, and credit in the release notes unless you ask
  to stay anonymous.

## In scope

- The binary (proxy, console, deploy commands), the Worker sources, and the
  release scripts and workflows.
- The safety boundaries: target checks for loopback, private and metadata
  addresses; the provider egress gate; credential handling and redaction.
- Credential or secret leakage into logs, errors, API responses or release
  artifacts.

## Out of scope

- Misconfigured deployments: a console exposed without TLS, weak
  credentials, or a proxy deliberately bound to an open network.
- Vulnerabilities in Cloudflare, Vercel or other third-party services;
  report those upstream. Dependency advisories are tracked here by
  Dependabot and the audit workflow.
