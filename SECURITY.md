# Security Policy

## Reporting a vulnerability

Report a security issue privately through GitHub's
[private vulnerability reporting][pvr] for this repository.
Do not open a public issue: public advisories are live attacks.

## Supported versions

Each bargo release follows a Rust release. Only the **latest release** receives
security fixes. The prior release may get a fix when the gap is critical and an
upgrade is not yet possible; no earlier ones do.

## Confinement

Build scripts and proc macros run with narrowed permissions, but confinement is
incomplete. See the [What is confined] table in the README for what each
platform can still do. Do not rely on bargo's confinement as a security
boundary today.

[pvr]: https://github.com/gilescope/bargo/security/advisories/new
[What is confined]: https://github.com/gilescope/bargo#what-is-confined
