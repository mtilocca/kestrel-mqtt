//! Turns `KESTREL_CA_FILE` (a PEM or DER certificate) into the `CA_DER`
//! constant. No variable: an empty constant, and the firmware refuses to
//! connect over TLS (it never skips verification).

use std::env;
use std::fs;
use std::path::PathBuf;

use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-env-changed=KESTREL_CA_FILE");
    let der: Vec<u8> = match env::var("KESTREL_CA_FILE") {
        Ok(path) if !path.is_empty() => {
            println!("cargo:rerun-if-changed={path}");
            let bytes = fs::read(&path).map_err(|e| format!("KESTREL_CA_FILE={path}: {e}"))?;
            if bytes.starts_with(b"-----BEGIN") {
                CertificateDer::from_pem_slice(&bytes)
                    .map_err(|e| format!("KESTREL_CA_FILE={path}: {e}"))?
                    .to_vec()
            } else {
                bytes
            }
        }
        _ => Vec::new(),
    };
    let out = PathBuf::from(env::var("OUT_DIR")?).join("ca.rs");
    fs::write(out, format!("&{der:?}"))?;
    Ok(())
}
