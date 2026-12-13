// makes a private certificate authority and a server certificate signed by it
// usage: cargo run -p async_server --bin gen_cert -- chat.modestmightweb.com localhost
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use std::env;
use std::fs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // every name or ip clients will type to reach the server
    let names: Vec<String> = env::args().skip(1).collect();
    if names.is_empty() {
        eprintln!("usage: gen_cert name [more names or ips]");
        eprintln!("example: gen_cert chat.modestmightweb.com localhost");
        std::process::exit(1);
    }

    // the ca is what clients trust, it only ever signs our one server certificate
    let mut ca_params = CertificateParams::new(Vec::<String>::new())?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "chat private ca");
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_key = KeyPair::generate()?;
    let ca_cert = ca_params.self_signed(&ca_key)?;

    // the server certificate lists the names it's valid for
    let mut server_params = CertificateParams::new(names.clone())?;
    server_params
        .distinguished_name
        .push(DnType::CommonName, names[0].clone());
    server_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    // strict clients (like python 3.13) want to see which ca key signed this
    server_params.use_authority_key_identifier_extension = true;
    let server_key = KeyPair::generate()?;
    let issuer = Issuer::new(ca_params, ca_key);
    let server_cert = server_params.signed_by(&server_key, &issuer)?;

    // the ca key isn't saved, to change names just run this again and hand out the new ca.pem
    fs::create_dir_all("certs")?;
    fs::write("certs/ca.pem", ca_cert.pem())?;
    fs::write("certs/server.pem", server_cert.pem())?;
    fs::write("certs/server.key", server_key.serialize_pem())?;

    println!("wrote certs/ca.pem      give this to clients (safe to share)");
    println!("wrote certs/server.pem  stays on the server");
    println!("wrote certs/server.key  stays on the server, keep it secret");
    println!("valid for: {}", names.join(", "));
    Ok(())
}
