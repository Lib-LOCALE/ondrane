//! Sensitive credentials (Last.fm password, web remote password, TLS private
//! key) stored in the operating system's credential vault instead of in plain
//! text inside `settings.json`.
//!
//! - Windows: Windows Credential Manager (`CredReadW` / `CredWriteW` /
//!   `CredDeleteW`), protected by the user's logon.
//! - Linux: Freedesktop Secret Service (`org.freedesktop.secrets`) over D-Bus.
//!   When no keyring daemon is running (headless sessions, minimal window
//!   managers), values stay in memory for the current session and are never
//!   written in clear text to `settings.json`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Setting keys that must live in the credential vault instead of `settings.json`.
pub const SECRET_KEYS: [&str; 2] = ["lastfm.pass", "remote.password"];

/// Vault key holding the web remote's PKCS#8 DER TLS private key (base64).
pub const REMOTE_TLS_KEY: &str = "remote.tls-key";

pub fn is_secret_key(key: &str) -> bool {
    SECRET_KEYS.contains(&key)
}

fn target_name(key: &str) -> String {
    match key {
        "lastfm.pass" => "Ondrane/lastfm-pass".to_string(),
        "remote.password" => "Ondrane/remote-password".to_string(),
        "remote.tls-key" => "Ondrane/remote-tls-key".to_string(),
        other => format!("Ondrane/{}", other.replace('.', "-")),
    }
}

fn cache() -> &'static Mutex<HashMap<String, Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Retrieve a secret value (empty string when absent or unavailable).
pub fn get(key: &str) -> String {
    if let Ok(c) = cache().lock() {
        if let Some(cached) = c.get(key) {
            return cached.clone().unwrap_or_default();
        }
    }
    let val = platform::get(&target_name(key)).ok().flatten();
    if let Ok(mut c) = cache().lock() {
        c.insert(key.to_string(), val.clone());
    }
    val.unwrap_or_default()
}

/// Store a secret value in the vault (an empty value deletes it).
/// Returns `true` when the effective value changed.
pub fn set(key: &str, value: &str) -> bool {
    if value.is_empty() {
        let had = !get(key).is_empty();
        delete(key);
        return had;
    }
    let current = get(key);
    if current == value {
        return false;
    }
    let _ = platform::set(&target_name(key), value);
    if let Ok(mut c) = cache().lock() {
        c.insert(key.to_string(), Some(value.to_string()));
    }
    true
}

/// Remove a secret from the vault and the in-memory cache.
pub fn delete(key: &str) {
    let _ = platform::delete(&target_name(key));
    if let Ok(mut c) = cache().lock() {
        c.insert(key.to_string(), None);
    }
}

fn migrate_from_settings_with(
    settings: &mut crate::settings::OndraneSettings,
    mut read: impl FnMut(&str) -> Option<String>,
    mut write: impl FnMut(&str, &str),
) -> bool {
    let mut dirty = false;
    for key in SECRET_KEYS {
        if let Some(val) = settings.extra.remove(key) {
            dirty = true;
            if let Some(s) = val.as_str().filter(|s| !s.is_empty()) {
                let existing = read(key);
                if existing.as_deref().unwrap_or_default().is_empty() {
                    write(key, s);
                }
            }
        }
    }
    dirty
}

/// Move any legacy plaintext secret found in `settings.extra` into the vault
/// and strip it from `settings.extra`. Returns `true` if `settings.extra` was
/// modified and should be re-saved.
pub fn migrate_from_settings(settings: &mut crate::settings::OndraneSettings) -> bool {
    migrate_from_settings_with(
        settings,
        |key| platform::get(&target_name(key)).ok().flatten(),
        |key, s| {
            let _ = platform::set(&target_name(key), s);
            if let Ok(mut c) = cache().lock() {
                c.insert(key.to_string(), Some(s.to_string()));
            }
        },
    )
}

#[cfg(target_os = "windows")]
mod platform {
    use std::io;
    use windows::core::{HSTRING, PWSTR};
    use windows::Win32::Foundation::ERROR_NOT_FOUND;
    use windows::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_FLAGS,
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    pub fn get(target: &str) -> io::Result<Option<String>> {
        let mut found: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `found` receives a buffer owned by Windows, released with CredFree below.
        match unsafe { CredReadW(&HSTRING::from(target), CRED_TYPE_GENERIC, None, &mut found) } {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => return Ok(None),
            Err(e) => return Err(io::Error::other(e)),
        }
        // SAFETY: CredReadW succeeded, so `found` points to a valid credential whose
        // blob is `CredentialBlobSize` bytes long; nothing is read after CredFree.
        let text = unsafe {
            let credential = &*found;
            let bytes = std::slice::from_raw_parts(
                credential.CredentialBlob,
                credential.CredentialBlobSize as usize,
            );
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            let text = String::from_utf16_lossy(&units);
            CredFree(found as *const _);
            text
        };
        Ok(Some(text))
    }

    pub fn set(target: &str, secret: &str) -> io::Result<()> {
        let mut name = wide(target);
        let mut user = wide("Ondrane");
        let mut blob: Vec<u8> = secret.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let credential = CREDENTIALW {
            Flags: CRED_FLAGS(0),
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(name.as_mut_ptr()),
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: PWSTR(user.as_mut_ptr()),
            ..Default::default()
        };
        // SAFETY: every pointer in `credential` stays valid for the duration of the call.
        let result = unsafe { CredWriteW(&credential, 0) };
        blob.fill(0);
        result.map_err(io::Error::other)
    }

    pub fn delete(target: &str) -> io::Result<()> {
        // SAFETY: plain call with a NUL-terminated target name.
        match unsafe { CredDeleteW(&HSTRING::from(target), CRED_TYPE_GENERIC, None) } {
            Ok(()) => Ok(()),
            Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => Ok(()),
            Err(e) => Err(io::Error::other(e)),
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::collections::HashMap;
    use std::io;
    use std::time::Duration;
    use zbus::blocking::Connection;
    use zbus::zvariant::{OwnedObjectPath, Value};

    const SERVICE: &str = "org.freedesktop.secrets";
    const SERVICE_PATH: &str = "/org/freedesktop/secrets";
    const DEFAULT_COLLECTION: &str = "/org/freedesktop/secrets/aliases/default";
    const SERVICE_IFACE: &str = "org.freedesktop.Secret.Service";
    const COLLECTION_IFACE: &str = "org.freedesktop.Secret.Collection";
    const ITEM_IFACE: &str = "org.freedesktop.Secret.Item";

    fn open() -> io::Result<(Connection, OwnedObjectPath)> {
        let conn = zbus::blocking::connection::Builder::session()
            .and_then(|b| b.method_timeout(Duration::from_secs(2)).build())
            .map_err(io::Error::other)?;
        let reply = conn
            .call_method(
                Some(SERVICE),
                SERVICE_PATH,
                Some(SERVICE_IFACE),
                "OpenSession",
                &("plain", Value::from("")),
            )
            .map_err(io::Error::other)?;
        let (_output, session): (zbus::zvariant::OwnedValue, OwnedObjectPath) =
            reply.body().deserialize().map_err(io::Error::other)?;
        Ok((conn, session))
    }

    fn search(conn: &Connection, target: &str) -> io::Result<Vec<OwnedObjectPath>> {
        let attrs = HashMap::from([("application", "ondrane"), ("secret-key", target)]);
        let reply = conn
            .call_method(
                Some(SERVICE),
                SERVICE_PATH,
                Some(SERVICE_IFACE),
                "SearchItems",
                &attrs,
            )
            .map_err(io::Error::other)?;
        let (unlocked, _locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) =
            reply.body().deserialize().map_err(io::Error::other)?;
        Ok(unlocked)
    }

    pub fn get(target: &str) -> io::Result<Option<String>> {
        let (conn, session) = open()?;
        let items = search(&conn, target)?;
        let Some(item) = items.first() else {
            return Ok(None);
        };
        let reply = conn
            .call_method(
                Some(SERVICE),
                SERVICE_PATH,
                Some(SERVICE_IFACE),
                "GetSecrets",
                &(vec![item.clone()], session),
            )
            .map_err(io::Error::other)?;
        let secrets: HashMap<OwnedObjectPath, (OwnedObjectPath, Vec<u8>, Vec<u8>, String)> =
            reply.body().deserialize().map_err(io::Error::other)?;
        let Some((_, _, value, _)) = secrets.get(item) else {
            return Ok(None);
        };
        Ok(Some(String::from_utf8_lossy(value).into_owned()))
    }

    pub fn set(target: &str, secret: &str) -> io::Result<()> {
        let (conn, session) = open()?;
        let attrs = HashMap::from([("application", "ondrane"), ("secret-key", target)]);
        let props: HashMap<&str, Value<'_>> = HashMap::from([
            (
                "org.freedesktop.Secret.Item.Label",
                Value::from(format!("Ondrane ({target})")),
            ),
            ("org.freedesktop.Secret.Item.Attributes", Value::from(attrs)),
        ]);
        let secret_struct = (
            session,
            Vec::<u8>::new(),
            secret.as_bytes().to_vec(),
            "text/plain",
        );
        let reply = conn
            .call_method(
                Some(SERVICE),
                DEFAULT_COLLECTION,
                Some(COLLECTION_IFACE),
                "CreateItem",
                &(props, secret_struct, true),
            )
            .map_err(io::Error::other)?;
        let (_item, _prompt): (OwnedObjectPath, OwnedObjectPath) =
            reply.body().deserialize().map_err(io::Error::other)?;
        Ok(())
    }

    pub fn delete(target: &str) -> io::Result<()> {
        let (conn, _session) = open()?;
        for item in search(&conn, target)? {
            let _ = conn.call_method(
                Some(SERVICE),
                item.as_str(),
                Some(ITEM_IFACE),
                "Delete",
                &(),
            );
        }
        Ok(())
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
mod platform {
    use std::io;

    pub fn get(_target: &str) -> io::Result<Option<String>> {
        Ok(None)
    }

    pub fn set(_target: &str, _secret: &str) -> io::Result<()> {
        Ok(())
    }

    pub fn delete(_target: &str) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_key_classification() {
        assert!(is_secret_key("lastfm.pass"));
        assert!(is_secret_key("remote.password"));
        assert!(!is_secret_key("remote.port"));
        assert!(!is_secret_key("lastfm.user"));
        assert_eq!(target_name("lastfm.pass"), "Ondrane/lastfm-pass");
        assert_eq!(target_name("remote.password"), "Ondrane/remote-password");
        assert_eq!(target_name(REMOTE_TLS_KEY), "Ondrane/remote-tls-key");
    }

    #[test]
    fn migrate_strips_plaintext_secrets_from_settings() {
        let mut s = crate::settings::OndraneSettings::default();
        s.set_extra("lastfm.pass", "legacy-pw");
        s.set_extra("remote.password", "legacy-remote");
        s.set_extra("remote.port", 9090);

        let vault = std::cell::RefCell::new(HashMap::from([(
            "remote.password".to_string(),
            "keep-existing".to_string(),
        )]));

        let changed = migrate_from_settings_with(
            &mut s,
            |k| vault.borrow().get(k).cloned(),
            |k, v| {
                vault.borrow_mut().insert(k.to_string(), v.to_string());
            },
        );
        assert!(changed);
        assert!(!s.extra.contains_key("lastfm.pass"));
        assert!(!s.extra.contains_key("remote.password"));
        assert_eq!(s.oi("remote.port"), 9090);
        // Empty vault entry is migrated; existing entry is preserved.
        assert_eq!(
            vault.borrow().get("lastfm.pass").map(String::as_str),
            Some("legacy-pw")
        );
        assert_eq!(
            vault.borrow().get("remote.password").map(String::as_str),
            Some("keep-existing")
        );
        assert!(!migrate_from_settings_with(
            &mut s,
            |k| vault.borrow().get(k).cloned(),
            |k, v| {
                vault.borrow_mut().insert(k.to_string(), v.to_string());
            }
        ));
    }

    #[test]
    fn platform_vault_roundtrip() {
        let target = format!("Ondrane/test-{}", std::process::id());
        // Skip cleanly in sessions without a credential vault (e.g. Windows
        // error 0x80070520 or headless Linux without Secret Service).
        match platform::get(&target) {
            Err(e) if e.to_string().contains("0x80070520") => return,
            Err(_) if cfg!(target_os = "linux") => return,
            found => assert_eq!(found.unwrap(), None),
        }
        if platform::set(&target, "s3crét-value").is_err() {
            return;
        }
        assert_eq!(
            platform::get(&target).unwrap().as_deref(),
            Some("s3crét-value")
        );
        platform::set(&target, "updated").unwrap();
        assert_eq!(platform::get(&target).unwrap().as_deref(), Some("updated"));
        platform::delete(&target).unwrap();
        assert_eq!(platform::get(&target).unwrap(), None);
        platform::delete(&target).unwrap();
    }
}
