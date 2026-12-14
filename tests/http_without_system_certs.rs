//! A host without a system certificate store, such as a minimal container,
//! must still get HTTP clients. Its own test binary, because it changes the
//! process environment the certificate loader reads. Linux only: macOS and
//! Windows always have a store, which their verifiers read from the OS.
#![cfg(target_os = "linux")]

#[test]
fn a_host_without_system_certificates_still_gets_a_client() {
    let empty = std::env::temp_dir().join(format!("mayara-no-certs-{}", std::process::id()));
    std::fs::create_dir_all(&empty).unwrap();
    // SAFETY: this binary's only test, so no other thread reads the environment.
    unsafe {
        std::env::set_var("SSL_CERT_FILE", empty.join("none.pem"));
        std::env::set_var("SSL_CERT_DIR", &empty);
    }

    assert!(
        reqwest::Client::builder().build().is_err(),
        "the system store should look empty, or this test proves nothing"
    );
    assert!(mayara::util::http_client().build().is_ok());

    std::fs::remove_dir_all(&empty).unwrap();
}
