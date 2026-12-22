use lg_daemon::tls::{cert_fingerprint, ensure_node_certificate};

#[test]
fn tls_cert_generation_and_fingerprint() {
    let tmp = tempfile::tempdir().unwrap();
    let cert_path = tmp.path().join("cert.pem");
    let key_path = tmp.path().join("key.pem");

    let fp1 = ensure_node_certificate("test_node", &cert_path, &key_path).unwrap();
    assert_eq!(fp1.len(), 64);

    let fp2 = cert_fingerprint(&cert_path).unwrap();
    assert_eq!(fp1, fp2);
}

#[cfg(unix)]
#[test]
fn only_the_owner_can_read_the_private_key() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let cert_path = tmp.path().join("cert.pem");
    let key_path = tmp.path().join("key.pem");
    let mode = || std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
    let loosen =
        || std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();

    ensure_node_certificate("test_node", &cert_path, &key_path).unwrap();
    assert_eq!(mode(), 0o600);

    // A key from an older version is restricted without being replaced.
    let key = std::fs::read(&key_path).unwrap();
    loosen();
    ensure_node_certificate("test_node", &cert_path, &key_path).unwrap();
    assert_eq!(mode(), 0o600);
    assert_eq!(std::fs::read(&key_path).unwrap(), key);

    // So is a leftover file that a new key is written into.
    loosen();
    std::fs::remove_file(&cert_path).unwrap();
    ensure_node_certificate("test_node", &cert_path, &key_path).unwrap();
    assert_eq!(mode(), 0o600);
}
