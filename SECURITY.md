# Security Policy

## Reporting a vulnerability

Please report security issues **privately**. Do not open a public issue for a
suspected vulnerability.

- Preferred: open a private [GitHub Security Advisory](https://github.com/lucheeseng827/freshet/security/advisories/new)
  with details and reproduction steps.
- If you cannot use Security Advisories, contact the maintainer through their GitHub
  profile ([@lucheeseng827](https://github.com/lucheeseng827)) to arrange a private channel.

We aim to acknowledge reports within a few business days and follow a 90-day
coordinated disclosure window, crediting reporters who wish to be named.

## Supported versions

Until 1.0, the latest published `0.x` minor is supported.

| Version | Supported |
|---------|-----------|
| latest `0.x` | ✅ |
| older | ❌ |

## Verifying a release

The release workflow (`.github/workflows/release.yml`) builds every published artifact
from the tagged source on GitHub's runners. The image is signed keylessly with
[Sigstore](https://www.sigstore.dev/), by that workflow's identity at the release
tag, and its build provenance is stored in this repository's attestations. For release
`v0.4.0`:

```sh
cosign verify docker.io/mancube/freshet:0.4.0 \
  --certificate-identity https://github.com/lucheeseng827/freshet/.github/workflows/release.yml@refs/tags/v0.4.0 \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
gh attestation verify oci://docker.io/mancube/freshet:0.4.0 --repo lucheeseng827/freshet
```

The Python packages are uploaded to PyPI by trusted publishing from the same
workflow, which PyPI records on each file.

## Security model — read before you deploy

Freshet parses SQL and never executes it: no surface opens a warehouse connection.

- **`freshet-serve` has no authentication in this version.** It binds to
  `127.0.0.1` by default and prints a warning if you bind anything else. Keep it on
  loopback or a trusted network; anyone who can reach it can read the project it
  serves and commit its state.
- **Hosted state tokens come from the environment only** (`FRESHET_STATE_TOKEN`),
  never from a flag, so they stay out of shell history and process listings.
- **State files are trusted input.** `state.json` decides what is considered already
  built; whoever can write it can make a plan skip work. Protect it like the code.
