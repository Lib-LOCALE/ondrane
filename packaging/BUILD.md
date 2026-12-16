# Building and packaging Ondrane

Use stable Rust (minimum 1.92 for Slint 1.18), a working C toolchain (for a few system bindings). No VLC or FFmpeg is needed: the media engine is pure Rust. Build with the committed lockfile.

```sh
cargo build --release --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

## Linux

The recommended distribution is the [upstream Flatpak](flatpak/README.md), built with `./packaging/flatpak/build.sh`. The native alternatives below need no extra runtime either.

On Debian/Ubuntu:

```sh
sudo apt install build-essential pkg-config libfontconfig1-dev libxkbcommon-dev libxkbcommon-x11-dev libasound2-dev
cargo xtask install
```

The per-user installer writes `~/.local/bin/ondrane`, a desktop entry, icons and notices under `~/.local/share/ondrane`. `cargo xtask appimage` stages an AppDir and creates an AppImage if `appimagetool` is available. The AppImage plays media on its own: the decoders are compiled into the executable. Official release archives contain the executable and notices and are built on Ubuntu 24.04; older distributions may need to build locally.

## Windows

Install the stable Rust MSVC toolchain, Visual Studio C++ Build Tools and NSIS 3 (`makensis` on PATH). End-user Windows 10/11 x64 machines also need the current [Microsoft Visual C++ x64 runtime](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist/); the CI executable imports `VCRUNTIME140.dll`.

```powershell
cargo build --release --locked
cargo xtask windows-installer
```

The installer is written to `target/Ondrane-Setup-<version>.exe`. It is per-user and includes the application and notices. Portable archives are assembled by the release workflow.

## Required distribution notices

```sh
cargo xtask licenses
```

This generates `target/third-party-licenses` from `cargo metadata --locked`, copies available upstream licence/copyright/notice files (including alternative licence texts), records versions in a CSV, includes MPL-covered `option-ext` source, and adds Inter/palette notices and the installed Rust toolchain’s standard-library copyright/licence bundle. It fails if a crate has no declared licence or no notice material can be found. README/source-header fallback material is retained for crates that put their terms there. This is an assembly tool, not an automatic legal interpretation of every licence expression or an inventory of separately installed native libraries.

Ship the generated directory, root `LICENSE` and `THIRD_PARTY_NOTICES.md` with the executable. The Windows, AppImage and CI release packaging paths do this. If distributing additional runtimes yourself, audit their exact-build licences and corresponding source obligations separately; do not call such a package an official Ondrane runtime bundle without doing that work.

## Artwork

`cargo xtask app-icons` derives platform PNG and ICO files from `packaging/ondrane.svg`. That canonical SVG was exported from `assets/branding/ondrane.vectorcraft` using VectorCraft. Motion is authored in `assets/branding/ondrane-motion.ecproj` using EffectCraft. See the branding brief for native sources, Lottie and SVG/GIF exports.

The original Juxtopposed Figma archive is not redistributed. To regenerate its CC BY pictograms, obtain the source from its Community listing, export a `.fig`, then run `cargo xtask figma /path/to/design.fig`. The task keeps the separately authored Ondrane app symbol and excludes the original cone. Preserve the attribution in `THIRD_PARTY_NOTICES.md`.
