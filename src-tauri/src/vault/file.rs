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
    getrandom::fill(&mut salt).map_err(|e| VaultError::Io(e.to_string()))?;
    getrandom::fill(&mut nonce).map_err(|e| VaultError::Io(e.to_string()))?;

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

    // Compatibility fixture: a vault written by the release that used aes-gcm 0.10 (v0.1.13),
    // sealed with the password below. It must keep opening with every later aes-gcm: this is
    // what proves the on-disk format did not move. Fake data only (example.com / RFC 5737).
    // Layout: version(1) m_cost(4) t_cost(4) p_cost(4) salt(16) nonce(12) ciphertext+tag.
    const FIXTURE_PASSWORD: &str = "fixture-password";
    const FIXTURE_HEX: &str = concat!(
        "01004c0000020000000100000029e19c549aac059839cb98230ca8f7f100ac4c",
        "1eda9358950c27dc14cd1e5f07bd5c97a4402e1b9f2f9c90e0c71a573836c04e",
        "b3cb97c89302a4c61d898ee733a1dc3810f969efd8fa6a440cd972712e8b80d0",
        "3d89a0f7efed0621cf4a19a9bb07ad95d7d8ff158f34bd421c2764e6fe01292f",
        "33b2bac572747a04c74afc41d2d5a712d81544aa3363dc5db7477b8923f8fb82",
        "844b4c835e46db04b6246a91ceb1abc078b5774941b0999ef8f6b83d6f012a62",
        "3b1d9a8b39cfbc9e62090c163552dbfcc10d2c847908175e056f73bcb94f2c12",
        "620a4bb31d7967cd170282a1316bd72eeda1a1829b5d344c6162d4359dc2e2f2",
        "ac0a664063996500e4d4200e12b00470d951c0da415de43f9c3cda36089055ea",
        "aa3c5ae66136f11bfed24c96af849ad66857561ae8da35ef45b489d1d567f3a4",
        "77e7775e3d911cc7518f3e4a50e573eaf1294e4c085f747035ed3cd13af54d3b",
        "31d2f21677e9b9753978b482acc6bfa575034e616ff9cf6c6285207372199db9",
        "2d1cd059fe80904bbf113e7af0c34bd925175eadab9b410d7de8d5fc90ac704d",
        "0482fd4e6bd0fc84ccecf8dc05632d7373765c8acd21343c24df95f115006473",
        "f0f32688d572cec476c08d5e4f3a5794659987ca21057016213f961abf12fef5",
        "89f68433c3ef3f6e170d35136e6309f04846a612031ebcab5381e7497b56a049",
        "3f1bb220a003ce2d65838f79d3eaa207292ba649af6e640febf34e5235a13c72",
        "c75faf5d7d2d6a9c1ee4ceeec8f164dd7014dcfc1455290832c6a01bc030b5ca",
        "2a4ce83137a704ed32d7ce853f27467f3b9ee134d759c6037d555a8daaad918f",
        "f5b136f255b91c220593489a224b437acbc8a6951d1d9e99a367b537d5cc95da",
        "a01f69177f3dc2ea8b2d964723a098cbd9332b52e7dbcc326e3f2d95cc50a23b",
        "303fa6c436714b21d4416c9b43ce4cfadef39cdcc314ad7462bd628eb8d60967",
        "43a5dd09a05512aa27b6d59c610158b7f951393f5e515a4a82f3698e7b160f7a",
        "069adcb09bb13869cbf6c8f1e47c1ab9f1645128154bc0ffa6da275c9c5e1c8f",
        "7ed7c8af886a8b0703262722c82e1811e643ee53db0c6c51e80f9a497062d3f0",
        "e10d0cd3b7bf51631b57b82106f6130cd99d584f2bbaeed0b5996ca291067dae",
        "ff5aa80099745a4bf3eb7c23b0a4bba96dd81f3680ed794527f4c6906a46693c",
        "19ce62abefddb88938e6cd20c7b4865bf2af0635e209fb149e37e583e2a22869",
        "3d63118a1cedac437eaa51948168132cc8084a1f665abac9cd4320a3409bb7a4",
        "313e41a733b7ab8b4eeb559ab5450d5a094525c565e7c9a784120b1102a47cff",
        "f380743d0df30f0a43f7353506d7c1b873aa316d4feb4fa6ac26e104db9e3c16",
        "62970e56a43313faf90b5ba2461d92d5842b7836e44e6bd6681e3d853cf44b00",
        "a1a8307efb293debf7db62fa981637585ec6d12e"
    );
    const FIXTURE_PLAINTEXT: &str = r#"{"nodes":[{"type":"folder","id":"11111111-1111-4111-8111-111111111111","name":"Example servers","defaults":{"username":"example-user","password":"example-pass-1"},"gateway":{"host":"bastion.example.com","port":2222,"username":"example-user"},"children":[{"type":"connection","id":"22222222-2222-4222-8222-222222222222","name":"web-01","conn":{"protocol":"ssh","host":"web-01.example.com","port":22,"credentials":{"username":"example-user","password":"example-pass-2"},"relay":{"url":"wss://relay.example.com","agent_id":"ABCD-EFGH-IJKL"},"always_prompt":false}}]},{"type":"connection","id":"33333333-3333-4333-8333-333333333333","name":"win-01","conn":{"protocol":"rdp","host":"win-01.example.com","credentials":{"username":"Administrator","domain":"EXAMPLE"},"always_prompt":true}}],"trash":[{"node":{"type":"connection","id":"44444444-4444-4444-8444-444444444444","name":"old-telnet","conn":{"protocol":"telnet","host":"192.0.2.10","port":23,"credentials":{},"always_prompt":false}}}]}"#;

    fn fixture_bytes() -> Vec<u8> {
        assert_eq!(FIXTURE_HEX.len() % 2, 0);
        (0..FIXTURE_HEX.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&FIXTURE_HEX[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn fixture_from_aes_gcm_0_10_opens_to_the_expected_document() {
        let bytes = fixture_bytes();
        // The header is the one the current code writes: VERSION 1 and the default KDF params.
        assert!(is_encrypted(&bytes));
        assert_eq!(bytes[0], 1);
        assert_eq!(u32::from_le_bytes(bytes[1..5].try_into().unwrap()), 19456);
        assert_eq!(u32::from_le_bytes(bytes[5..9].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(bytes[9..13].try_into().unwrap()), 1);

        let plain = open_document(&bytes, FIXTURE_PASSWORD).expect("fixture must open");
        assert_eq!(plain, FIXTURE_PLAINTEXT.as_bytes());

        let doc: crate::model::Document = serde_json::from_slice(&plain).unwrap();
        assert_eq!(doc.nodes.len(), 2);
        assert_eq!(doc.trash.len(), 1);
        match &doc.nodes[0] {
            crate::model::Node::Folder { name, children, .. } => {
                assert_eq!(name, "Example servers");
                assert_eq!(children.len(), 1);
            }
            other => panic!("expected a folder, got {other:?}"),
        }
        match &doc.nodes[1] {
            crate::model::Node::Connection { name, conn, .. } => {
                assert_eq!(name, "win-01");
                assert_eq!(conn.host, "win-01.example.com");
                assert!(conn.always_prompt);
            }
            other => panic!("expected a connection, got {other:?}"),
        }
    }

    #[test]
    fn fixture_fails_closed_with_the_wrong_password() {
        let bytes = fixture_bytes();
        assert!(matches!(
            open_document(&bytes, "not-the-fixture-password"),
            Err(VaultError::Crypto)
        ));
    }

    #[test]
    fn fixture_fails_closed_when_ciphertext_or_tag_is_tampered() {
        let good = fixture_bytes();
        // First ciphertext byte, a middle byte, and the last byte (inside the GCM tag).
        for idx in [41, good.len() / 2, good.len() - 1] {
            let mut bad = good.clone();
            bad[idx] ^= 0x01;
            assert!(
                matches!(open_document(&bad, FIXTURE_PASSWORD), Err(VaultError::Crypto)),
                "flipping byte {idx} must be rejected"
            );
        }
        // A truncated tag is rejected too.
        let truncated = &good[..good.len() - 1];
        assert!(matches!(
            open_document(truncated, FIXTURE_PASSWORD),
            Err(VaultError::Crypto)
        ));
    }
}
