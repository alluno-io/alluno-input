//! The input installer's contract with Windows, read from
//! `driver/windows/src/Installer.cs`: the bus is installed from an INF, so the
//! certificate the package ships is trusted before the bus is installed.

#![cfg(target_os = "windows")]

const INSTALLER: &str = include_str!("../../../driver/windows/src/Installer.cs");

fn method(name: &str) -> &'static str {
    let start = INSTALLER
        .find(&format!("static void {name}()"))
        .unwrap_or_else(|| panic!("Installer.cs declares {name}"));
    let rest = &INSTALLER[start..];
    let end = rest[1..]
        .find("\n        static ")
        .map_or(rest.len(), |at| at + 1);
    &rest[..end]
}

#[test]
fn regression_the_installer_trusts_its_certificate_before_the_bus() {
    let install = method("Install");
    let trust = install
        .find("TrustCertificate();")
        .expect("Install trusts the certificate");
    let bus = install
        .find("InstallVhid();")
        .expect("Install installs the bus");
    assert!(
        trust < bus,
        "the certificate is trusted before the bus is installed"
    );

    let trust = method("TrustCertificate");
    assert!(trust.contains("CertFileName"));
    assert!(trust.contains("-addstore -f Root"));
    assert!(trust.contains("-addstore -f TrustedPublisher"));
    assert!(INSTALLER.contains("const string CertFileName = \"Alluno.cer\";"));
}

#[test]
fn the_certificate_leaves_by_its_thumbprint_and_stays_for_the_display_driver() {
    let uninstall = method("Uninstall");
    assert!(uninstall.contains("UntrustCertificate();"));

    let untrust = method("UntrustCertificate");
    assert!(untrust.contains("FindOemInf(\"allunovdd.inf\") != null"));
    assert!(untrust.contains(".Thumbprint"));
    assert!(untrust.contains("-delstore Root {0}"));
    assert!(untrust.contains("-delstore TrustedPublisher {0}"));
    assert!(!untrust.contains("\\\"Alluno\\\""));
}
