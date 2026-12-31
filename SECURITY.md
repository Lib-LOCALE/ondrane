# Security policy

Ondrane is preview software. Security fixes target the latest preview and the main branch.

Report suspected vulnerabilities privately through GitHub’s **Security → Report a vulnerability** for this repository. Include a minimal reproduction, affected versions and the expected impact. Do not post credentials or private media in an issue.

Local files are demuxed and decoded by the built-in pure-Rust engine (no C codec code); update Ondrane to get decoder fixes. Release packages and in-app updates are signed with Minisign Ed25519; see [`CODE_SIGNING_POLICY.md`](CODE_SIGNING_POLICY.md).

The optional web remote is disabled by default. When enabled, it listens on `127.0.0.1` only unless local-network access is explicitly enabled, always requires a password, and uses HTTPS with a local self-signed certificate. Credentials are stored in the OS credential vault rather than in `settings.json`. Enable local-network access only on a trusted network and do not expose it to the Internet. Screen/window capture uses desktop permission portals.
