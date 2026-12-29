# Code signing policy / Politique de signature

> **Status / État:** Windows installers (`Ondrane-Setup-*.exe`) and executables (`ondrane-*-windows-x86_64.exe`) are **not Authenticode-signed** at this time; Windows SmartScreen may show a warning on first run.
> Every release asset and in-app update (`latest.json` + binaries) distributed through GitHub Releases is **signed with Minisign (Ed25519)** and verified by Ondrane before installation.
>
> Les installeurs (`Ondrane-Setup-*.exe`) et exécutables Windows (`ondrane-*-windows-x86_64.exe`) ne portent **pas de signature Windows Authenticode** pour le moment ; Windows SmartScreen peut afficher un avertissement au premier lancement.
> Chaque livrable et mise à jour (`latest.json` + binaires) publiés sur GitHub Releases est **signé avec Minisign (Ed25519)** et vérifié par Ondrane avant installation.

## Minisign public key / Clé publique Minisign

Public key file: [`minisign.pub`](minisign.pub)

```text
RWRMSc/Y8XBQYqlVwcvfIBo6eeKXSDkl16qSgqbxlTH32whpF64Chip5
```

### Verify a download / Vérifier un téléchargement

Download the artifact and its matching `.minisig` file from [GitHub Releases](https://github.com/Lib-LOCALE/ondrane/releases), then run:

```sh
minisign -Vm <fichier> -P RWRMSc/Y8XBQYqlVwcvfIBo6eeKXSDkl16qSgqbxlTH32whpF64Chip5
```

The trusted comment binds the project, version and filename (`ondrane v<version> <fichier>`).

## Release provenance / Fabrication des versions

Public installers and packages (`Ondrane-Setup-*.exe`, `ondrane-*-windows-x86_64.exe`, `.zip`, `ondrane-*-linux-x86_64`, `.tar.gz`, and `.flatpak`) for [Ondrane](https://github.com/Lib-LOCALE/ondrane) are built on GitHub-hosted runners from this repository via GitHub Actions (`.github/workflows/release.yml`).

The private Minisign signing key is never committed to Git and is stored only in GitHub Actions secrets with an offline backup.

## Team roles / Rôles

- **Committers and reviewers / Auteurs et relecteurs** : [Lib-LOCALE](https://github.com/Lib-LOCALE)
- **Approvers / Approbateurs** : [Lib-LOCALE](https://github.com/Lib-LOCALE)

## Privacy and security / Vie privée et sécurité

- **Updates**: at launch (when enabled) or on request from the About dialog, Ondrane reads `latest.json` and `latest.json.minisig` over HTTPS from GitHub Releases. If a newer version exists and the user confirms, it downloads the package and its signature, checks the Ed25519 signature, trusted comment and SHA-256 hash before applying it. No user data is sent.
- **Credentials**: the Last.fm password, the web remote password and the web remote TLS private key are stored in the OS credential vault (Windows Credential Manager / Linux Freedesktop Secret Service), never in plain text in `settings.json`.
- **Web remote**: disabled by default. When enabled, it listens on `127.0.0.1` only unless local-network access is explicitly turned on, always requires a password, requires `POST` for commands, rate-limits failed logins, and serves HTTPS using a local self-signed ECDSA P-256 certificate.
