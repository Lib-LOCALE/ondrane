//! Native HTTPS updater backed by Minisign Ed25519 signature verification
//! (pure Rust via `ureq`, `rustls-rustcrypto`, `minisign-verify`, and `sha2`).
//!
//! No external `curl` process is spawned. Every manifest and binary is verified
//! against the hard-coded public key and its trusted comment (`ondrane v<ver>
//! <filename>`) before anything is written to its final path or executed.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use minisign_verify::{PublicKey, Signature};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Hard-coded Minisign Ed25519 public key (matching `minisign.pub`).
pub const MINISIGN_PUBKEY: &str = "RWRMSc/Y8XBQYqlVwcvfIBo6eeKXSDkl16qSgqbxlTH32whpF64Chip5";

/// Signed manifest endpoints on GitHub Releases.
pub const LATEST_MANIFEST_URL: &str =
    "https://github.com/Lib-LOCALE/ondrane/releases/latest/download/latest.json";
pub const LATEST_MANIFEST_SIG_URL: &str =
    "https://github.com/Lib-LOCALE/ondrane/releases/latest/download/latest.json.minisig";

/// Only download URLs starting with this prefix are accepted from the manifest.
pub const ALLOWED_DOWNLOAD_PREFIX: &str =
    "https://github.com/Lib-LOCALE/ondrane/releases/download/";

const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_SIG_BYTES: u64 = 4 * 1024;
const MAX_ASSET_BYTES: u64 = 150 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct PlatformAsset {
    pub url: String,
    pub sig_url: String,
    pub sha256: String,
    pub filename: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Manifest {
    pub version: String,
    #[serde(default)]
    pub notes_url: Option<String>,
    pub platforms: BTreeMap<String, PlatformAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    pub manifest: Manifest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateStage {
    Downloading,
    Verifying,
    Installing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Installer or replacement executable launched; caller should quit.
    Restarting,
    /// Managed package (e.g. Flatpak): open the releases page instead.
    OpenReleasesPage(String),
}

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("network error: {0}")]
    Network(String),
    #[error("invalid update URL: {0}")]
    InvalidUrl(String),
    #[error("invalid update manifest: {0}")]
    InvalidManifest(String),
    #[error("signature verification failed: {0}")]
    InvalidSignature(String),
    #[error("SHA-256 mismatch (expected {expected}, got {actual})")]
    HashMismatch { expected: String, actual: String },
    #[error("no update package available for this platform")]
    UnsupportedPlatform,
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn validate_release_url(url: &str) -> Result<(), UpdateError> {
    if !url.starts_with(ALLOWED_DOWNLOAD_PREFIX) {
        return Err(UpdateError::InvalidUrl(url.to_string()));
    }
    Ok(())
}

pub fn expected_trusted_comment(version: &str, filename: &str) -> String {
    let ver = version.trim().trim_start_matches(['v', 'V']);
    format!("ondrane v{ver} {filename}")
}

/// Strictly verify a Minisign Ed25519 signature and its trusted comment.
/// Rejects legacy non-prehashed signatures, tampered payloads, wrong keys,
/// and mismatched trusted comments.
pub fn verify_signed_bytes(
    pubkey_b64: &str,
    data: &[u8],
    sig_text: &str,
    expected_comment: &str,
) -> Result<(), UpdateError> {
    let pk = PublicKey::from_base64(pubkey_b64.trim())
        .map_err(|e| UpdateError::InvalidSignature(e.to_string()))?;
    let sig =
        Signature::decode(sig_text).map_err(|e| UpdateError::InvalidSignature(e.to_string()))?;
    pk.verify(data, &sig, false)
        .map_err(|e| UpdateError::InvalidSignature(e.to_string()))?;
    let comment = sig.trusted_comment().trim();
    if comment != expected_comment {
        return Err(UpdateError::InvalidSignature(format!(
            "unexpected trusted comment (expected '{expected_comment}', got '{comment}')"
        )));
    }
    Ok(())
}

fn verify_sha256(data: &[u8], expected_hex: &str) -> Result<(), UpdateError> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    let actual = sha256_hex(data);
    if expected.len() != 64 || actual != expected {
        return Err(UpdateError::HashMismatch { expected, actual });
    }
    Ok(())
}

fn build_agent(body_timeout: Duration) -> ureq::Agent {
    crate::engine::ensure_tls_provider();
    ureq::Agent::config_builder()
        .https_only(true)
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_recv_response(Some(Duration::from_secs(15)))
        .timeout_recv_body(Some(body_timeout))
        .user_agent(concat!("Ondrane/", env!("CARGO_PKG_VERSION")))
        .http_status_as_error(true)
        .build()
        .new_agent()
}

fn fetch_bytes(url: &str, limit: u64, body_timeout: Duration) -> Result<Vec<u8>, UpdateError> {
    if !url.starts_with("https://") {
        return Err(UpdateError::InvalidUrl(url.to_string()));
    }
    let agent = build_agent(body_timeout);
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| UpdateError::Network(e.to_string()))?;
    let mut reader = resp.into_body().into_reader().take(limit + 1);
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        return Err(UpdateError::Network(format!(
            "response exceeded {limit} bytes"
        )));
    }
    Ok(buf)
}

pub fn parse_and_verify_manifest(
    manifest_bytes: &[u8],
    manifest_sig_text: &str,
    pubkey_b64: &str,
) -> Result<Manifest, UpdateError> {
    let manifest: Manifest = serde_json::from_slice(manifest_bytes)
        .map_err(|e| UpdateError::InvalidManifest(e.to_string()))?;
    let ver = manifest.version.trim().trim_start_matches(['v', 'V']);
    if ver.is_empty() {
        return Err(UpdateError::InvalidManifest("empty version".into()));
    }
    let comment = expected_trusted_comment(ver, "latest.json");
    verify_signed_bytes(pubkey_b64, manifest_bytes, manifest_sig_text, &comment)?;
    Ok(manifest)
}

/// Fetch and verify `latest.json` from GitHub Releases.
/// Returns `Ok(Some(...))` when a newer signed version is available.
pub fn check_for_update(current_version: &str) -> Result<Option<AvailableUpdate>, UpdateError> {
    let manifest_bytes = fetch_bytes(
        LATEST_MANIFEST_URL,
        MAX_MANIFEST_BYTES,
        Duration::from_secs(15),
    )?;
    let sig_bytes = fetch_bytes(
        LATEST_MANIFEST_SIG_URL,
        MAX_SIG_BYTES,
        Duration::from_secs(15),
    )?;
    let sig_text =
        String::from_utf8(sig_bytes).map_err(|e| UpdateError::InvalidSignature(e.to_string()))?;
    let manifest = parse_and_verify_manifest(&manifest_bytes, &sig_text, MINISIGN_PUBKEY)?;
    if crate::system::is_newer(&manifest.version, current_version) {
        Ok(Some(AvailableUpdate { manifest }))
    } else {
        Ok(None)
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlatformTarget {
    WindowsInstaller,
    WindowsPortable,
    LinuxBinary,
    Flatpak,
}

fn current_platform_target() -> PlatformTarget {
    #[cfg(target_os = "windows")]
    {
        if let (Ok(exe), Some(install_dir)) = (
            std::env::current_exe(),
            crate::system::registry::get_string(
                crate::system::registry::HKCU,
                "Software\\Ondrane",
                "InstallDir",
            ),
        ) {
            let exe_dir = exe
                .parent()
                .map(|p| p.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let inst = install_dir
                .trim_end_matches(['\\', '/'])
                .to_ascii_lowercase();
            if !inst.is_empty() && exe_dir == inst {
                return PlatformTarget::WindowsInstaller;
            }
        }
        PlatformTarget::WindowsPortable
    }
    #[cfg(target_os = "linux")]
    {
        if Path::new("/.flatpak-info").exists() {
            PlatformTarget::Flatpak
        } else {
            PlatformTarget::LinuxBinary
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        PlatformTarget::Flatpak
    }
}

fn old_binary_path(exe: &Path) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(".old");
    exe.with_file_name(name)
}

fn staged_binary_path(exe: &Path) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(".new");
    exe.with_file_name(name)
}

/// Remove the `.old` executable left behind by a portable self-update.
pub fn cleanup_old_binary() {
    if let Ok(exe) = std::env::current_exe() {
        let old = old_binary_path(&exe);
        if old.exists() {
            let _ = fs::remove_file(old);
        }
    }
}

/// Download, cryptographically verify (Minisign + trusted comment + SHA-256),
/// and install the update package appropriate for this installation.
pub fn download_and_apply(
    update: &AvailableUpdate,
    on_stage: impl Fn(UpdateStage),
) -> Result<ApplyOutcome, UpdateError> {
    let target = current_platform_target();
    let asset_key = match target {
        PlatformTarget::Flatpak => {
            let url = update
                .manifest
                .notes_url
                .clone()
                .filter(|u| u.starts_with("https://"))
                .unwrap_or_else(|| crate::system::RELEASES_PAGE_URL.to_string());
            return Ok(ApplyOutcome::OpenReleasesPage(url));
        }
        PlatformTarget::WindowsInstaller => "windows-x86_64-installer",
        PlatformTarget::WindowsPortable => "windows-x86_64-exe",
        PlatformTarget::LinuxBinary => "linux-x86_64-bin",
    };

    let asset = update
        .manifest
        .platforms
        .get(asset_key)
        .ok_or(UpdateError::UnsupportedPlatform)?;

    validate_release_url(&asset.url)?;
    validate_release_url(&asset.sig_url)?;
    if asset.filename.contains(['/', '\\']) || asset.filename.contains("..") {
        return Err(UpdateError::InvalidManifest("unsafe filename".into()));
    }

    on_stage(UpdateStage::Downloading);
    let data = fetch_bytes(&asset.url, MAX_ASSET_BYTES, Duration::from_secs(120))?;
    let sig_bytes = fetch_bytes(&asset.sig_url, MAX_SIG_BYTES, Duration::from_secs(15))?;
    let sig_text =
        String::from_utf8(sig_bytes).map_err(|e| UpdateError::InvalidSignature(e.to_string()))?;

    on_stage(UpdateStage::Verifying);
    let comment = expected_trusted_comment(&update.manifest.version, &asset.filename);
    verify_signed_bytes(MINISIGN_PUBKEY, &data, &sig_text, &comment)?;
    verify_sha256(&data, &asset.sha256)?;

    on_stage(UpdateStage::Installing);
    match target {
        PlatformTarget::WindowsInstaller => apply_windows_installer(&asset.filename, &data),
        PlatformTarget::WindowsPortable | PlatformTarget::LinuxBinary => {
            apply_binary_replacement(&data)
        }
        PlatformTarget::Flatpak => unreachable!(),
    }
}

fn apply_windows_installer(filename: &str, data: &[u8]) -> Result<ApplyOutcome, UpdateError> {
    let path = std::env::temp_dir().join(filename);
    let mut f = fs::File::create(&path)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    std::process::Command::new(&path)
        .args(["/S", "/RELAUNCH"])
        .spawn()?;
    Ok(ApplyOutcome::Restarting)
}

fn apply_binary_replacement(data: &[u8]) -> Result<ApplyOutcome, UpdateError> {
    let exe = std::env::current_exe()?;
    let staged = staged_binary_path(&exe);
    {
        let mut f = fs::File::create(&staged)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(target_os = "windows")]
    {
        let old = old_binary_path(&exe);
        let _ = fs::remove_file(&old);
        fs::rename(&exe, &old)?;
        if let Err(e) = fs::rename(&staged, &exe) {
            let _ = fs::rename(&old, &exe);
            let _ = fs::remove_file(&staged);
            return Err(e.into());
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        fs::rename(&staged, &exe)?;
    }
    std::process::Command::new(&exe).spawn()?;
    Ok(ApplyOutcome::Restarting)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PUBKEY: &str = "RWQ3xkIwF8J0hzaXM9Ewm2S5u36Kn0aUL+ei8gL0sXPLklnKXNNBJvok";
    const TEST_PAYLOAD: &[u8] = b"ondrane-test-artifact-v26.12.10";
    const TEST_SIG: &str = "\
untrusted comment: signature from minisign secret key
RUQ3xkIwF8J0hyhmluRi9rhjmGtvRdNHuUbzXzc9VTPb3WLPC3aVmENDmu1fB0dwik6kWkV2RdyFcJqfU/nENMgGTnGLCsKuGAM=
trusted comment: ondrane v26.12.10 sample.bin
pG9z49MUAfbITVdwEeDPxk0el7wq+FSj3c+sZ9SxRGNtfb8vk4iJa9yx4SsEoKUzwjFylYJjbXpV+PNCr6y3Dg==";

    #[test]
    fn minisign_verification_accepts_valid_and_rejects_tampered() {
        verify_signed_bytes(
            TEST_PUBKEY,
            TEST_PAYLOAD,
            TEST_SIG,
            "ondrane v26.12.10 sample.bin",
        )
        .unwrap();

        // 1 flipped byte in payload must fail.
        let mut tampered = TEST_PAYLOAD.to_vec();
        tampered[0] ^= 1;
        assert!(verify_signed_bytes(
            TEST_PUBKEY,
            &tampered,
            TEST_SIG,
            "ondrane v26.12.10 sample.bin"
        )
        .is_err());

        // Different trusted comment (version or filename rollback/swap) must fail.
        assert!(verify_signed_bytes(
            TEST_PUBKEY,
            TEST_PAYLOAD,
            TEST_SIG,
            "ondrane v26.12.9 sample.bin"
        )
        .is_err());
        assert!(verify_signed_bytes(
            TEST_PUBKEY,
            TEST_PAYLOAD,
            TEST_SIG,
            "ondrane v26.12.10 other.bin"
        )
        .is_err());

        // Wrong public key (production key vs throwaway test key) must fail.
        assert!(verify_signed_bytes(
            MINISIGN_PUBKEY,
            TEST_PAYLOAD,
            TEST_SIG,
            "ondrane v26.12.10 sample.bin"
        )
        .is_err());
    }

    #[test]
    fn sha256_and_url_validation() {
        let digest = sha256_hex(TEST_PAYLOAD);
        verify_sha256(TEST_PAYLOAD, &digest).unwrap();
        assert!(verify_sha256(b"tampered", &digest).is_err());

        validate_release_url(
            "https://github.com/Lib-LOCALE/ondrane/releases/download/v26.12.10/Ondrane-Setup-26.12.10.exe",
        )
        .unwrap();
        assert!(validate_release_url(
            "http://github.com/Lib-LOCALE/ondrane/releases/download/v26.12.10/a.exe"
        )
        .is_err());
        assert!(validate_release_url("https://example.com/ondrane/a.exe").is_err());
    }

    #[test]
    fn manifest_parsing_and_version_ordering() {
        let raw = br#"{
            "version": "26.12.10",
            "notes_url": "https://github.com/Lib-LOCALE/ondrane/releases/tag/v26.12.10",
            "platforms": {
                "windows-x86_64-installer": {
                    "url": "https://github.com/Lib-LOCALE/ondrane/releases/download/v26.12.10/Ondrane-Setup-26.12.10.exe",
                    "sig_url": "https://github.com/Lib-LOCALE/ondrane/releases/download/v26.12.10/Ondrane-Setup-26.12.10.exe.minisig",
                    "sha256": "0000000000000000000000000000000000000000000000000000000000000000",
                    "filename": "Ondrane-Setup-26.12.10.exe"
                }
            }
        }"#;
        let m: Manifest = serde_json::from_slice(raw).unwrap();
        assert_eq!(m.version, "26.12.10");
        assert!(crate::system::is_newer(&m.version, "26.12.9"));
        assert!(!crate::system::is_newer("26.12.9", "26.12.10"));
    }

    #[test]
    fn embedded_pubkey_is_valid_minisign_ed25519() {
        PublicKey::from_base64(MINISIGN_PUBKEY).unwrap();
    }
}
