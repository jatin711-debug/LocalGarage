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
