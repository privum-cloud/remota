use std::path::Path;

use crate::vault::{derive_key, open, seal, KdfParams, VaultError};

const VERSION: u8 = 1;
const HEADER_LEN: usize = 1 + 4 + 4 + 4 + 16 + 12; // 41

pub fn save_document(
    path: &Path,
    password: &str,
    params: KdfParams,
    plaintext: &[u8],
) -> Result<(), VaultError> {
    let mut salt = [0u8; 16];
    let mut nonce = [0u8; 12];
    getrandom::getrandom(&mut salt).map_err(|e| VaultError::Io(e.to_string()))?;
    getrandom::getrandom(&mut nonce).map_err(|e| VaultError::Io(e.to_string()))?;

    let key = derive_key(password, &salt, params);
    let ciphertext = seal(&key, &nonce, plaintext);

    let mut buf = Vec::with_capacity(HEADER_LEN + ciphertext.len());
    buf.push(VERSION);
    buf.extend_from_slice(&params.m_cost.to_le_bytes());
    buf.extend_from_slice(&params.t_cost.to_le_bytes());
    buf.extend_from_slice(&params.p_cost.to_le_bytes());
    buf.extend_from_slice(&salt);
    buf.extend_from_slice(&nonce);
    buf.extend_from_slice(&ciphertext);

    write_private_atomic(path, &buf)
}

/// Replace `path` with `bytes` so that a reader — or the next start of the app — sees either
/// the old file or the complete new one, never a part of it, and so that only the owner can
/// read the result.
///
/// The vault is rewritten on every edit. Writing it in place meant that a crash, a full disk
/// or a power cut half-way through left a truncated file where every connection used to be.
/// Here the bytes go to a sibling temporary file, are flushed to disk, and only then renamed
/// over the destination; the rename is atomic on the same filesystem.
///
/// The mode is 0600 and a directory created on the way is 0700: a plaintext export holds
/// passwords, and even the sealed vault is nobody else's business on a shared machine.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), VaultError> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    let io = |e: std::io::Error| VaultError::Io(e.to_string());

    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(io)?;
    }

    let tmp = {
        let mut s = path.as_os_str().to_owned();
        s.push(format!(".tmp-{}", std::process::id()));
        std::path::PathBuf::from(s)
    };
    let written = (|| -> std::io::Result<()> {
        // `create_new`: never follow or reuse something already sitting at the temporary name.
        let _ = std::fs::remove_file(&tmp);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(io(e));
    }
    // Make the rename itself durable. Failing to is not worth failing the save over: the new
    // file is complete and in place either way.
    if let Some(parent) = parent {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

pub fn load_document(path: &Path, password: &str) -> Result<Vec<u8>, VaultError> {
    let buf = std::fs::read(path).map_err(|e| VaultError::Io(e.to_string()))?;
    open_document(&buf, password)
}

/// `true` if `bytes` look like a sealed document (the VERSION byte plus at least a full
/// header), as opposed to plaintext JSON (which begins with `{`). The discriminator is the
/// header, not the file extension, because exported files get renamed. Used to auto-detect
/// encrypted vs plaintext on import.
pub fn is_encrypted(bytes: &[u8]) -> bool {
    bytes.first() == Some(&VERSION) && bytes.len() >= HEADER_LEN
}

/// Decrypt an already-read sealed document — the same format `save_document` writes. Split
/// out of `load_document` so the import path can sniff and decrypt from bytes it already has.
pub fn open_document(bytes: &[u8], password: &str) -> Result<Vec<u8>, VaultError> {
    if bytes.len() < HEADER_LEN || bytes[0] != VERSION {
        return Err(VaultError::BadFormat);
    }
    let m_cost = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
    let t_cost = u32::from_le_bytes(bytes[5..9].try_into().unwrap());
    let p_cost = u32::from_le_bytes(bytes[9..13].try_into().unwrap());
    let salt: [u8; 16] = bytes[13..29].try_into().unwrap();
    let nonce: [u8; 12] = bytes[29..41].try_into().unwrap();
    let ciphertext = &bytes[41..];

    let params = KdfParams { m_cost, t_cost, p_cost };
    // Reject any header whose KDF params aren't the ones we write. Every file this app
    // produces (the vault and exports) seals with `KdfParams::default()`; refusing anything
    // else keeps an untrusted or corrupt import header from driving Argon2 to panic
    // (m_cost < MIN_M_COST) or to a pathological allocation (m_cost near u32::MAX), before any
    // key is derived. If the default is ever changed, bump VERSION and migrate here.
    if params != KdfParams::default() {
        return Err(VaultError::BadFormat);
    }
    let key = derive_key(password, &salt, params);
    open(&key, &nonce, ciphertext)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::KdfParams;

    fn tmp_path(name: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        // nome único por teste; sem Date/rand: usa o nome do teste.
        p.push(format!("remota-test-{name}.dat"));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn mode_of(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn tmp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("remota-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_saved_vault_is_readable_by_its_owner_only() {
        let path = tmp_dir("mode").join("vault.dat");
        save_document(&path, "pw", KdfParams::default(), b"{}").unwrap();
        assert_eq!(mode_of(&path), 0o600);
    }

    #[test]
    fn saving_over_a_world_readable_vault_tightens_it() {
        // Vaults written by earlier versions were created with the default mode.
        use std::os::unix::fs::PermissionsExt;
        let path = tmp_dir("tighten").join("vault.dat");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        save_document(&path, "pw", KdfParams::default(), b"{}").unwrap();
        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(load_document(&path, "pw").unwrap(), b"{}");
    }

    #[test]
    fn a_directory_created_for_the_vault_is_private() {
        let dir = tmp_dir("newdir").join("remota");
        save_document(&dir.join("vault.dat"), "pw", KdfParams::default(), b"{}").unwrap();
        assert_eq!(mode_of(&dir), 0o700);
    }

    #[test]
    fn a_save_leaves_no_temporary_file_behind() {
        let dir = tmp_dir("leftover");
        save_document(&dir.join("vault.dat"), "pw", KdfParams::default(), b"{}").unwrap();
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["vault.dat"]);
    }

    #[test]
    fn a_failed_write_leaves_the_previous_file_intact() {
        // The destination is replaced only by a rename of a complete file. Make that rename
        // impossible (the destination is a non-empty directory) and check nothing was lost and
        // nothing was left behind — the same guarantee a full disk or a crash relies on.
        let dir = tmp_dir("failed");
        let dest = dir.join("vault.dat");
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("keep"), b"precious").unwrap();

        assert!(write_private_atomic(&dest, b"new bytes").is_err());
        assert_eq!(std::fs::read(dest.join("keep")).unwrap(), b"precious");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["vault.dat"], "the temporary file must be cleaned up");
    }

    #[test]
    fn save_then_load_roundtrips() {
        let path = tmp_path("roundtrip");
        save_document(&path, "mestra", KdfParams::default(), b"{\"nodes\":[]}").unwrap();
        let got = load_document(&path, "mestra").unwrap();
        assert_eq!(got, b"{\"nodes\":[]}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn load_with_wrong_password_fails() {
        let path = tmp_path("wrongpw");
        save_document(&path, "mestra", KdfParams::default(), b"segredo").unwrap();
        assert!(matches!(
            load_document(&path, "errada"),
            Err(crate::vault::VaultError::Crypto)
        ));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn nonce_and_salt_differ_between_saves() {
        let p1 = tmp_path("rng1");
        let p2 = tmp_path("rng2");
        save_document(&p1, "m", KdfParams::default(), b"x").unwrap();
        save_document(&p2, "m", KdfParams::default(), b"x").unwrap();
        let a = std::fs::read(&p1).unwrap();
        let b = std::fs::read(&p2).unwrap();
        // bytes 13..41 = salt(16)+nonce(12) devem diferir (aleatórios)
        assert_ne!(a[13..41], b[13..41]);
        std::fs::remove_file(&p1).ok();
        std::fs::remove_file(&p2).ok();
    }

    #[test]
    fn is_encrypted_true_for_sealed_bytes() {
        let path = tmp_path("sniff-sealed");
        save_document(&path, "pw", KdfParams::default(), b"{\"nodes\":[]}").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(is_encrypted(&bytes), "a sealed vault file must sniff as encrypted");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn is_encrypted_false_for_plaintext_json() {
        assert!(!is_encrypted(b"{\"nodes\":[]}"));
    }

    #[test]
    fn is_encrypted_false_for_short_bytes() {
        // Starts with the VERSION byte but is shorter than a full header.
        assert!(!is_encrypted(&[1u8, 2, 3]));
    }

    #[test]
    fn open_document_roundtrips() {
        let path = tmp_path("open-roundtrip");
        save_document(&path, "pw", KdfParams::default(), b"secret payload").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let got = open_document(&bytes, "pw").unwrap();
        assert_eq!(got, b"secret payload");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn open_document_wrong_password_errs() {
        let path = tmp_path("open-wrongpw");
        save_document(&path, "pw", KdfParams::default(), b"secret payload").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(matches!(
            open_document(&bytes, "nope"),
            Err(crate::vault::VaultError::Crypto)
        ));
        std::fs::remove_file(&path).ok();
    }

    fn header_with_mcost(m_cost: u32) -> Vec<u8> {
        let mut buf = vec![VERSION];
        buf.extend_from_slice(&m_cost.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes()); // t_cost (default)
        buf.extend_from_slice(&1u32.to_le_bytes()); // p_cost (default)
        buf.extend_from_slice(&[0u8; 16]); // salt
        buf.extend_from_slice(&[0u8; 12]); // nonce
        buf.extend_from_slice(&[0u8; 48]); // arbitrary "ciphertext" bytes
        buf
    }

    #[test]
    fn kdf_defaults_and_version_are_pinned() {
        // `open_document` rejects any header whose KDF params != `KdfParams::default()`, and it is
        // shared by the live-vault load path. So changing these defaults would make EVERY existing
        // vault and export stop opening. If you change them you MUST bump VERSION and add a
        // migration branch in `open_document`. This test pins the coupling so it can't drift
        // silently.
        let d = KdfParams::default();
        assert_eq!(
            (d.m_cost, d.t_cost, d.p_cost),
            (19456, 2, 1),
            "KDF defaults changed — bump VERSION and migrate in open_document"
        );
        assert_eq!(VERSION, 1, "on-disk VERSION changed — add a migration path");
    }

    #[test]
    fn open_document_rejects_nondefault_params() {
        // A header whose KDF params aren't the ones we write must be rejected as BadFormat
        // BEFORE any key derivation — otherwise a hostile import file could drive Argon2 to
        // panic (m_cost < MIN_M_COST) or attempt a multi-TiB allocation (m_cost = u32::MAX).
        let nondefault = header_with_mcost(19457); // default m_cost is 19456
        assert!(matches!(
            open_document(&nondefault, "pw"),
            Err(crate::vault::VaultError::BadFormat)
        ));
        // Regression guards for the dangerous inputs: these must NOT panic or allocate — the
        // param check rejects them before Argon2 runs. (Only safe to call once the guard exists.)
        assert!(matches!(
            open_document(&header_with_mcost(0), "pw"), // would panic in Params::new (m_cost < MIN)
            Err(crate::vault::VaultError::BadFormat)
        ));
        assert!(matches!(
            open_document(&header_with_mcost(u32::MAX), "pw"), // would attempt a ~4 TiB allocation
            Err(crate::vault::VaultError::BadFormat)
        ));
    }
}
