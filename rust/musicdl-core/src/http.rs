//! HTTPS client defaults for MusicDL's direct requests.

pub fn client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    #[cfg(target_os = "linux")]
    let builder = builder.tls_certs_merge(bundled_roots());
    builder
}

pub fn blocking_client_builder() -> reqwest::blocking::ClientBuilder {
    let builder = reqwest::blocking::Client::builder();
    #[cfg(target_os = "linux")]
    let builder = builder.tls_certs_merge(bundled_roots());
    builder
}

#[cfg(any(target_os = "linux", test))]
fn bundled_roots() -> impl Iterator<Item = reqwest::Certificate> {
    use std::sync::LazyLock;

    // Merge the Mozilla roots into Linux's native store so installations with
    // missing CA files still work and locally installed roots remain trusted.
    static ROOTS: LazyLock<Vec<reqwest::Certificate>> = LazyLock::new(|| {
        webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .map(|cert| {
                reqwest::Certificate::from_der(cert.as_ref()).expect("bundled CA certificate")
            })
            .collect()
    });
    ROOTS.iter().cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_roots_can_initialize_https_without_platform_roots() {
        assert!(bundled_roots().count() > 50);
        reqwest::Client::builder()
            .tls_certs_only(bundled_roots())
            .build()
            .expect("async client with bundled certificates");
        reqwest::blocking::Client::builder()
            .tls_certs_only(bundled_roots())
            .build()
            .expect("blocking client with bundled certificates");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_builders_work_with_an_empty_system_trust_store() {
        const CHILD: &str = "MUSICDL_TEST_EMPTY_TRUST_STORE";
        if std::env::var_os(CHILD).is_some() {
            let error = reqwest::Client::builder().build().unwrap_err();
            assert!(
                format!("{error:?}").contains("No CA certificates were loaded from the system")
            );
            client_builder()
                .build()
                .expect("async client with fallback roots");
            blocking_client_builder()
                .build()
                .expect("blocking client with fallback roots");
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "http::tests::linux_builders_work_with_an_empty_system_trust_store",
            ])
            .env(CHILD, "1")
            .env_remove("SSL_CERT_FILE")
            .env("SSL_CERT_DIR", directory.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
