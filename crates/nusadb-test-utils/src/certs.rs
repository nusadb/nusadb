//! Certificates for the TLS tests, made when a test asks for them. No private key is kept in the
//! repository, and none outlives the test that made it.

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};

/// A certificate and its private key, both PEM.
#[derive(Debug)]
pub struct CertKey {
    pub cert: String,
    pub key: String,
}

/// A certificate authority with a server and a client certificate it signed, for mutual TLS.
#[derive(Debug)]
pub struct MutualTls {
    /// The authority's certificate, PEM.
    pub ca: String,
    /// The server's, valid for `localhost`.
    pub server: CertKey,
    pub client: CertKey,
}

/// A self-signed server certificate, valid for `localhost`.
#[must_use]
pub fn localhost() -> CertKey {
    let key = new_key();
    let cert = server_params().self_signed(&key).expect("sign");
    CertKey {
        cert: cert.pem(),
        key: key.serialize_pem(),
    }
}

#[must_use]
pub fn mutual_tls() -> MutualTls {
    let mut params = named("NusaDB Test CA", &[]);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let key = new_key();
    let ca = params.self_signed(&key).expect("sign").pem();
    let issuer = Issuer::new(params, key);
    MutualTls {
        ca,
        server: signed(&server_params(), &issuer),
        client: signed(
            &leaf("testclient", &[], ExtendedKeyUsagePurpose::ClientAuth),
            &issuer,
        ),
    }
}

fn new_key() -> KeyPair {
    KeyPair::generate().expect("generate a key")
}

fn signed(params: &CertificateParams, issuer: &Issuer<'_, KeyPair>) -> CertKey {
    let key = new_key();
    CertKey {
        cert: params.signed_by(&key, issuer).expect("sign").pem(),
        key: key.serialize_pem(),
    }
}

fn server_params() -> CertificateParams {
    leaf(
        "localhost",
        &["localhost"],
        ExtendedKeyUsagePurpose::ServerAuth,
    )
}

fn leaf(name: &str, hosts: &[&str], purpose: ExtendedKeyUsagePurpose) -> CertificateParams {
    let mut params = named(name, hosts);
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![purpose];
    params
}

fn named(name: &str, hosts: &[&str]) -> CertificateParams {
    let hosts: Vec<String> = hosts.iter().map(|host| (*host).to_owned()).collect();
    let mut params = CertificateParams::new(hosts).expect("host names");
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, name);
    params
}
