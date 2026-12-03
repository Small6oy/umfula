//! TLS Certificate Management (0x0801) and TLS Client Management (0x0802), on endpoint 0.
//!
//! A controller that wants recordings pushed (Push AV Stream Transport) first gives the camera the
//! recording server's root certificate, has the camera make a key pair and a CSR for its client
//! certificate, gives it the signed certificate, and names the server (host and port) as a TLS
//! endpoint. A push transport then names that endpoint; uploads use its root and client certificate
//! (`upload_config`).
//!
//! Everything is fabric-scoped and kept in one JSON file next to the client's Matter state, so it
//! survives restarts. Status codes follow connectedhomeip's clusters
//! (src/app/clusters/tls-certificate-management-server, tls-client-management-server).

use std::num::NonZeroU8;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rs_matter::dm::clusters::decl::tls_certificate_management as cert;
use rs_matter::dm::clusters::decl::tls_client_management as client;
use rs_matter::dm::{ArrayAttributeRead, Cluster, Dataver, InvokeContext, ReadContext};
use rs_matter::error::{Error, ErrorCode};
use rs_matter::tlv::{Nullable, OctetStr, TLVBuilderParent};
use rs_matter::with;
use serde::{Deserialize, Serialize};

/// Table sizes: the spec's minimum (5) for each.
pub const MAX_ROOTS: u8 = 5;
pub const MAX_CLIENTS: u8 = 5;
pub const MAX_ENDPOINTS: u8 = 5;
/// Highest CAID, CCDID and TLS endpoint ID.
const MAX_ID: u16 = 65534;
const MAX_CERT_BYTES: usize = 3000;
const NONCE_BYTES: usize = 32;
const MAX_INTERMEDIATES: usize = 10;

#[derive(Serialize, Deserialize, Clone)]
struct Root {
    fabric: u8,
    caid: u16,
    der: Vec<u8>,
}

#[derive(Serialize, Deserialize, Clone)]
struct ClientCert {
    fabric: u8,
    ccdid: u16,
    /// The key pair made for the CSR, PKCS#8 DER.
    key: Vec<u8>,
    cert: Option<Vec<u8>>,
    intermediates: Vec<Vec<u8>>,
}

#[derive(Serialize, Deserialize, Clone)]
struct TlsEndpoint {
    fabric: u8,
    id: u16,
    hostname: Vec<u8>,
    port: u16,
    caid: u16,
    ccdid: Option<u16>,
    /// Push transports that use it: it cannot be removed while any do.
    refs: u8,
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct Data {
    roots: Vec<Root>,
    clients: Vec<ClientCert>,
    endpoints: Vec<TlsEndpoint>,
}

/// What an upload to a TLS endpoint needs (it connects to the host and port of the transport's URL).
#[derive(Clone)]
pub struct EndpointTls {
    pub root: Vec<u8>,
    /// The client certificate chain (certificate, then intermediates) and its key (PKCS#8 DER).
    pub client: Option<(Vec<Vec<u8>>, Vec<u8>)>,
}

pub struct TlsStore {
    path: PathBuf,
    data: Mutex<Data>,
}

/// The lowest ID not used by `taken`.
fn free_id(taken: impl Iterator<Item = u16>) -> Option<u16> {
    let mut used: Vec<u16> = taken.collect();
    used.sort_unstable();
    let mut id = 0u16;
    for u in used {
        if u == id {
            id = id.checked_add(1)?;
        } else if u > id {
            break;
        }
    }
    (id <= MAX_ID).then_some(id)
}

fn sha256(der: &[u8]) -> [u8; 32] {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, der);
    d.as_ref().try_into().unwrap_or([0; 32])
}

/// A certificate that parses and is valid now.
fn usable_cert(der: &[u8]) -> bool {
    match x509_parser::parse_x509_certificate(der) {
        Ok((_, c)) => c.validity().is_valid(),
        Err(_) => false,
    }
}

impl TlsStore {
    pub fn load(path: PathBuf) -> Self {
        let data = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Self { path, data: Mutex::new(data) }
    }

    /// Runs `f` on the tables and keeps the result on disk when it changed something.
    fn with<R>(&self, changes: bool, f: impl FnOnce(&mut Data) -> R) -> R {
        let mut d = self.data.lock().unwrap();
        let r = f(&mut d);
        if changes {
            let tmp = self.path.with_extension("tmp");
            if let Ok(json) = serde_json::to_vec(&*d) {
                if std::fs::write(&tmp, json).is_ok() {
                    let _ = std::fs::rename(&tmp, &self.path);
                }
            }
        }
        r
    }

    /// The TLS settings of endpoint `id` of `fabric`, for an upload.
    pub fn endpoint_tls(&self, fabric: u8, id: u16) -> Option<EndpointTls> {
        self.with(false, |d| {
            let ep = d.endpoints.iter().find(|e| e.fabric == fabric && e.id == id)?;
            let root = d.roots.iter().find(|r| r.fabric == fabric && r.caid == ep.caid)?.der.clone();
            let client = match ep.ccdid {
                Some(ccdid) => {
                    let c = d.clients.iter().find(|c| c.fabric == fabric && c.ccdid == ccdid)?;
                    let mut chain = vec![c.cert.clone()?];
                    chain.extend(c.intermediates.iter().cloned());
                    Some((chain, c.key.clone()))
                }
                None => None,
            };
            Some(EndpointTls { root, client })
        })
    }

    /// Push transports referencing endpoint `id`: +1 on allocate, -1 on deallocate. False: no such endpoint.
    pub fn add_ref(&self, fabric: u8, id: u16, delta: i8) -> bool {
        self.with(true, |d| match d.endpoints.iter_mut().find(|e| e.fabric == fabric && e.id == id) {
            Some(e) => {
                e.refs = (e.refs as i16 + delta as i16).clamp(0, 255) as u8;
                true
            }
            None => false,
        })
    }

    /// Everything of a fabric that was removed.
    pub fn remove_fabric(&self, fabric: u8) {
        self.with(true, |d| {
            d.roots.retain(|r| r.fabric != fabric);
            d.clients.retain(|c| c.fabric != fabric);
            d.endpoints.retain(|e| e.fabric != fabric);
        });
    }
}

/// A rustls client configuration for an upload to `t`: its root only, and its client certificate.
pub fn upload_config(t: &EndpointTls) -> Result<Arc<rustls::ClientConfig>, String> {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(t.root.clone())).map_err(|e| format!("root certificate: {e}"))?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let inner = rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .map_err(|e| format!("root certificate: {e}"))?;
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NameFallback { inner }));
    let cfg = match &t.client {
        Some((chain, key)) => builder
            .with_client_auth_cert(
                chain.iter().map(|c| CertificateDer::from(c.clone())).collect(),
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.clone())),
            )
            .map_err(|e| format!("client certificate: {e}"))?,
        None => builder.with_no_client_auth(),
    };
    Ok(Arc::new(cfg))
}

/// The server's chain is checked against the provisioned root as usual; only the name check has a
/// fallback, as OpenSSL (curl) has: a certificate without subjectAltName is taken for the host its
/// subject CN names. The connectedhomeip push AV server's certificates are like that.
#[derive(Debug)]
struct NameFallback {
    inner: Arc<rustls::client::WebPkiServerVerifier>,
}

impl rustls::client::danger::ServerCertVerifier for NameFallback {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        match self.inner.verify_server_cert(end_entity, intermediates, server_name, ocsp, now) {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName | rustls::CertificateError::NotValidForNameContext { .. },
            )) if cn_names(end_entity, &server_name.to_str()) => Ok(rustls::client::danger::ServerCertVerified::assertion()),
            r => r,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// The certificate has no subjectAltName and its subject CN is .
fn cn_names(der: &[u8], host: &str) -> bool {
    let Ok((_, c)) = x509_parser::parse_x509_certificate(der) else { return false };
    if c.subject_alternative_name().ok().flatten().is_some() {
        return false;
    }
    c.subject().iter_common_name().any(|cn| cn.as_str().is_ok_and(|n| n.eq_ignore_ascii_case(host)))
}

/// A new P-256 key pair (PKCS#8 DER).
fn new_key() -> Option<Vec<u8>> {
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
    EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &aws_lc_rs::rand::SystemRandom::new())
        .ok()
        .map(|d| d.as_ref().to_vec())
}

/// The CSR (PKCS#10 DER, ecdsa-with-SHA256) for key `pkcs8`, and the nonce signed with it (raw r || s).
fn csr_and_nonce_signature(pkcs8: &[u8], nonce: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8).ok()?;
    let sig = kp.sign(&aws_lc_rs::rand::SystemRandom::new(), nonce).ok()?.as_ref().to_vec();
    let key = rcgen::KeyPair::try_from(pkcs8).ok()?;
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).ok()?;
    params.distinguished_name.push(rcgen::DnType::CommonName, "umfula camera");
    let csr = params.serialize_request(&key).ok()?;
    Some((csr.der().to_vec(), sig))
}

/// The key's public point is the one in certificate `der`.
fn cert_matches_key(der: &[u8], pkcs8: &[u8]) -> bool {
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
    let Ok(kp) = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8) else { return false };
    match x509_parser::parse_x509_certificate(der) {
        Ok((_, c)) => c.public_key().subject_public_key.data.as_ref() == kp.public_key().as_ref(),
        Err(_) => false,
    }
}

fn err(code: ErrorCode) -> Error {
    code.into()
}

// ---------------------------------------------------------------------------------------------
// TLS Certificate Management
// ---------------------------------------------------------------------------------------------

pub struct TlsCertHandler {
    dataver: Dataver,
    store: &'static TlsStore,
}

impl TlsCertHandler {
    pub const CLUSTER: Cluster<'static> = cert::FULL_CLUSTER.with_revision(1).with_attrs(with!(required)).with_cmds(with!(
        cert::CommandId::ProvisionRootCertificate
            | cert::CommandId::FindRootCertificate
            | cert::CommandId::LookupRootCertificate
            | cert::CommandId::RemoveRootCertificate
            | cert::CommandId::ClientCSR
            | cert::CommandId::ProvisionClientCertificate
            | cert::CommandId::FindClientCertificate
            | cert::CommandId::LookupClientCertificate
            | cert::CommandId::RemoveClientCertificate
    ));

    pub const fn new(dataver: Dataver, store: &'static TlsStore) -> Self {
        Self { dataver, store }
    }
}

fn write_root<P: TLVBuilderParent>(b: cert::TLSCertStructBuilder<P>, r: &Root, with_cert: bool) -> Result<P, Error> {
    b.caid(r.caid)?
        .certificate(with_cert.then(|| OctetStr::new(&r.der)))?
        .fabric_index(Some(r.fabric))?
        .end()
}

fn write_client<P: TLVBuilderParent>(
    b: cert::TLSClientCertificateDetailStructBuilder<P>,
    c: &ClientCert,
    with_cert: bool,
) -> Result<P, Error> {
    let b = b
        .ccdid(c.ccdid)?
        .client_certificate(with_cert.then(|| Nullable::new(c.cert.as_deref().map(OctetStr::new))))?;
    let b = if with_cert {
        let mut a = b.intermediate_certificates()?.some()?;
        for i in &c.intermediates {
            a = a.push(OctetStr::new(i))?;
        }
        a.end()?
    } else {
        b.intermediate_certificates()?.none()
    };
    b.fabric_index(Some(c.fabric))?.end()
}

impl cert::ClusterAsyncHandler for TlsCertHandler {
    const CLUSTER: Cluster<'static> = Self::CLUSTER;

    fn lifecycle(&self, _ctx: impl rs_matter::dm::HandlerContext, op: rs_matter::dm::LifecycleOp) -> Result<(), Error> {
        // A removed fabric takes its certificates and TLS endpoints with it.
        if let rs_matter::dm::LifecycleOp::FabricRemoval { fab_idx } = op {
            self.store.remove_fabric(fab_idx.get());
        }
        Ok(())
    }

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    async fn max_root_certificates(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(MAX_ROOTS)
    }

    async fn max_client_certificates(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(MAX_CLIENTS)
    }

    async fn provisioned_root_certificates<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        builder: ArrayAttributeRead<cert::TLSCertStructArrayBuilder<P>, cert::TLSCertStructBuilder<P>>,
    ) -> Result<P, Error> {
        let attr = ctx.attr();
        let rows: Vec<Root> =
            self.store.with(false, |d| d.roots.iter().filter(|r| !attr.fab_filter || r.fabric == attr.fab_idx).cloned().collect());
        // The certificates themselves only through FindRootCertificate: a list of them does not fit a message.
        match builder {
            ArrayAttributeRead::ReadAll(mut b) => {
                for r in &rows {
                    b = write_root(b.push()?, r, false)?;
                }
                b.end()
            }
            ArrayAttributeRead::ReadOne(i, b) => write_root(b, rows.get(i as usize).ok_or(err(ErrorCode::ConstraintError))?, false),
            ArrayAttributeRead::ReadNone(b) => b.end(),
        }
    }

    async fn provisioned_client_certificates<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        builder: ArrayAttributeRead<cert::TLSClientCertificateDetailStructArrayBuilder<P>, cert::TLSClientCertificateDetailStructBuilder<P>>,
    ) -> Result<P, Error> {
        let attr = ctx.attr();
        let rows: Vec<ClientCert> =
            self.store.with(false, |d| d.clients.iter().filter(|c| !attr.fab_filter || c.fabric == attr.fab_idx).cloned().collect());
        match builder {
            ArrayAttributeRead::ReadAll(mut b) => {
                for c in &rows {
                    b = write_client(b.push()?, c, false)?;
                }
                b.end()
            }
            ArrayAttributeRead::ReadOne(i, b) => write_client(b, rows.get(i as usize).ok_or(err(ErrorCode::ConstraintError))?, false),
            ArrayAttributeRead::ReadNone(b) => b.end(),
        }
    }

    async fn handle_provision_root_certificate<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: cert::ProvisionRootCertificateRequest<'_>,
        response: cert::ProvisionRootCertificateResponseBuilder<P>,
    ) -> Result<P, Error> {
        let fabric = ctx.cmd().fab_idx;
        let der = request.certificate()?.0.to_vec();
        let caid = request.caid()?.into_option();
        if der.len() > MAX_CERT_BYTES {
            return Err(err(ErrorCode::ConstraintError));
        }
        let fp = sha256(&der);
        let id = self.store.with(false, |d| {
            if d.roots.iter().any(|r| r.fabric == fabric && sha256(&r.der) == fp) {
                return Err(ErrorCode::AlreadyExists);
            }
            match caid {
                None if d.roots.iter().filter(|r| r.fabric == fabric).count() >= MAX_ROOTS as usize => Err(ErrorCode::ResourceExhausted),
                None => free_id(d.roots.iter().filter(|r| r.fabric == fabric).map(|r| r.caid)).ok_or(ErrorCode::ResourceExhausted),
                Some(id) if id > MAX_ID => Err(ErrorCode::ConstraintError),
                Some(id) if !d.roots.iter().any(|r| r.fabric == fabric && r.caid == id) => Err(ErrorCode::NotFound),
                Some(id) => Ok(id),
            }
        });
        let id = id.map_err(err)?;
        if !usable_cert(&der) {
            return Err(err(ErrorCode::DynamicConstraintError));
        }
        self.store.with(true, |d| {
            d.roots.retain(|r| !(r.fabric == fabric && r.caid == id));
            d.roots.push(Root { fabric, caid: id, der });
        });
        log::info!("umfula-matter: TLS root certificate {id} provisioned (fabric {fabric})");
        ctx.notify_own_attr_changed(cert::AttributeId::ProvisionedRootCertificates as _);
        response.caid(id)?.end()
    }

    async fn handle_find_root_certificate<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: cert::FindRootCertificateRequest<'_>,
        response: cert::FindRootCertificateResponseBuilder<P>,
    ) -> Result<P, Error> {
        let fabric = ctx.cmd().fab_idx;
        let caid = request.caid()?.into_option();
        if caid.is_some_and(|c| c > MAX_ID) {
            return Err(err(ErrorCode::ConstraintError));
        }
        let rows: Vec<Root> = self.store.with(false, |d| {
            d.roots.iter().filter(|r| r.fabric == fabric && caid.is_none_or(|c| c == r.caid)).cloned().collect()
        });
        if rows.is_empty() {
            return Err(err(ErrorCode::NotFound));
        }
        let mut b = response.certificate_details()?;
        for r in &rows {
            b = write_root(b.push()?, r, true)?;
        }
        b.end()?.end()
    }

    async fn handle_lookup_root_certificate<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: cert::LookupRootCertificateRequest<'_>,
        response: cert::LookupRootCertificateResponseBuilder<P>,
    ) -> Result<P, Error> {
        let fabric = ctx.cmd().fab_idx;
        let fp = request.fingerprint()?.0;
        if fp.len() > 64 {
            return Err(err(ErrorCode::ConstraintError));
        }
        let id = self.store.with(false, |d| d.roots.iter().find(|r| r.fabric == fabric && sha256(&r.der)[..] == *fp).map(|r| r.caid));
        response.caid(id.ok_or(err(ErrorCode::NotFound))?)?.end()
    }

    async fn handle_remove_root_certificate(&self, ctx: impl InvokeContext, request: cert::RemoveRootCertificateRequest<'_>) -> Result<(), Error> {
        let fabric = ctx.cmd().fab_idx;
        let caid = request.caid()?;
        if caid > MAX_ID {
            return Err(err(ErrorCode::ConstraintError));
        }
        self.store
            .with(true, |d| {
                if d.endpoints.iter().any(|e| e.fabric == fabric && e.caid == caid) {
                    return Err(ErrorCode::InvalidInState);
                }
                let before = d.roots.len();
                d.roots.retain(|r| !(r.fabric == fabric && r.caid == caid));
                if d.roots.len() == before { Err(ErrorCode::NotFound) } else { Ok(()) }
            })
            .map_err(err)?;
        ctx.notify_own_attr_changed(cert::AttributeId::ProvisionedRootCertificates as _);
        Ok(())
    }

    async fn handle_client_csr<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: cert::ClientCSRRequest<'_>,
        response: cert::ClientCSRResponseBuilder<P>,
    ) -> Result<P, Error> {
        let fabric = ctx.cmd().fab_idx;
        let nonce = request.nonce()?.0.to_vec();
        let ccdid = request.ccdid()?.into_option();
        if nonce.len() != NONCE_BYTES {
            return Err(err(ErrorCode::ConstraintError));
        }
        // A new key pair, or (rotation) the one of an existing CCDID.
        let (id, key) = match ccdid {
            Some(id) => {
                if id > MAX_ID {
                    return Err(err(ErrorCode::ConstraintError));
                }
                let key = self.store.with(false, |d| d.clients.iter().find(|c| c.fabric == fabric && c.ccdid == id).map(|c| c.key.clone()));
                (id, key.ok_or(err(ErrorCode::NotFound))?)
            }
            None => {
                let id = self
                    .store
                    .with(false, |d| {
                        if d.clients.iter().filter(|c| c.fabric == fabric).count() >= MAX_CLIENTS as usize {
                            return None;
                        }
                        free_id(d.clients.iter().filter(|c| c.fabric == fabric).map(|c| c.ccdid))
                    })
                    .ok_or(err(ErrorCode::ResourceExhausted))?;
                (id, new_key().ok_or(err(ErrorCode::Failure))?)
            }
        };
        let (csr, sig) = csr_and_nonce_signature(&key, &nonce).ok_or(err(ErrorCode::Failure))?;
        if ccdid.is_none() {
            self.store.with(true, |d| d.clients.push(ClientCert { fabric, ccdid: id, key, cert: None, intermediates: Vec::new() }));
            ctx.notify_own_attr_changed(cert::AttributeId::ProvisionedClientCertificates as _);
        }
        log::info!("umfula-matter: TLS client key {id} made, CSR {} bytes (fabric {fabric})", csr.len());
        response.ccdid(id)?.csr(OctetStr::new(&csr))?.nonce_signature(OctetStr::new(&sig))?.end()
    }

    async fn handle_provision_client_certificate(
        &self,
        ctx: impl InvokeContext,
        request: cert::ProvisionClientCertificateRequest<'_>,
    ) -> Result<(), Error> {
        let fabric = ctx.cmd().fab_idx;
        let ccdid = request.ccdid()?;
        let der = request.client_certificate()?.0.to_vec();
        if ccdid > MAX_ID || der.len() > MAX_CERT_BYTES {
            return Err(err(ErrorCode::ConstraintError));
        }
        if !usable_cert(&der) {
            return Err(err(ErrorCode::DynamicConstraintError));
        }
        let mut intermediates = Vec::new();
        for i in request.intermediate_certificates()?.iter() {
            let i = i?.0.to_vec();
            if i.len() > MAX_CERT_BYTES || intermediates.len() >= MAX_INTERMEDIATES {
                return Err(err(ErrorCode::ConstraintError));
            }
            if !usable_cert(&i) {
                return Err(err(ErrorCode::DynamicConstraintError));
            }
            intermediates.push(i);
        }
        let fp = sha256(&der);
        self.store
            .with(true, |d| {
                if d.clients.iter().any(|c| c.fabric == fabric && c.cert.as_deref().is_some_and(|x| sha256(x) == fp)) {
                    return Err(ErrorCode::AlreadyExists);
                }
                let c = d.clients.iter_mut().find(|c| c.fabric == fabric && c.ccdid == ccdid).ok_or(ErrorCode::NotFound)?;
                if !cert_matches_key(&der, &c.key) {
                    return Err(ErrorCode::DynamicConstraintError);
                }
                c.cert = Some(der);
                c.intermediates = intermediates;
                Ok(())
            })
            .map_err(err)?;
        log::info!("umfula-matter: TLS client certificate {ccdid} provisioned (fabric {fabric})");
        ctx.notify_own_attr_changed(cert::AttributeId::ProvisionedClientCertificates as _);
        Ok(())
    }

    async fn handle_find_client_certificate<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: cert::FindClientCertificateRequest<'_>,
        response: cert::FindClientCertificateResponseBuilder<P>,
    ) -> Result<P, Error> {
        let fabric = ctx.cmd().fab_idx;
        let ccdid = request.ccdid()?.into_option();
        if ccdid.is_some_and(|c| c > MAX_ID) {
            return Err(err(ErrorCode::ConstraintError));
        }
        let rows: Vec<ClientCert> = self.store.with(false, |d| {
            d.clients.iter().filter(|c| c.fabric == fabric && ccdid.is_none_or(|i| i == c.ccdid)).cloned().collect()
        });
        if rows.is_empty() {
            return Err(err(ErrorCode::NotFound));
        }
        let mut b = response.certificate_details()?;
        for c in &rows {
            b = write_client(b.push()?, c, true)?;
        }
        b.end()?.end()
    }

    async fn handle_lookup_client_certificate<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: cert::LookupClientCertificateRequest<'_>,
        response: cert::LookupClientCertificateResponseBuilder<P>,
    ) -> Result<P, Error> {
        let fabric = ctx.cmd().fab_idx;
        let fp = request.fingerprint()?.0;
        if fp.len() > 64 {
            return Err(err(ErrorCode::ConstraintError));
        }
        let id = self.store.with(false, |d| {
            d.clients.iter().find(|c| c.fabric == fabric && c.cert.as_deref().is_some_and(|x| sha256(x)[..] == *fp)).map(|c| c.ccdid)
        });
        response.ccdid(id.ok_or(err(ErrorCode::NotFound))?)?.end()
    }

    async fn handle_remove_client_certificate(
        &self,
        ctx: impl InvokeContext,
        request: cert::RemoveClientCertificateRequest<'_>,
    ) -> Result<(), Error> {
        let fabric = ctx.cmd().fab_idx;
        let ccdid = request.ccdid()?;
        if ccdid > MAX_ID {
            return Err(err(ErrorCode::ConstraintError));
        }
        self.store
            .with(true, |d| {
                if d.endpoints.iter().any(|e| e.fabric == fabric && e.ccdid == Some(ccdid)) {
                    return Err(ErrorCode::InvalidInState);
                }
                let before = d.clients.len();
                d.clients.retain(|c| !(c.fabric == fabric && c.ccdid == ccdid));
                if d.clients.len() == before { Err(ErrorCode::NotFound) } else { Ok(()) }
            })
            .map_err(err)?;
        ctx.notify_own_attr_changed(cert::AttributeId::ProvisionedClientCertificates as _);
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// TLS Client Management
// ---------------------------------------------------------------------------------------------

pub struct TlsClientHandler {
    dataver: Dataver,
    store: &'static TlsStore,
}

impl TlsClientHandler {
    pub const CLUSTER: Cluster<'static> = client::FULL_CLUSTER.with_revision(1).with_attrs(with!(required)).with_cmds(with!(
        client::CommandId::ProvisionEndpoint | client::CommandId::FindEndpoint | client::CommandId::RemoveEndpoint
    ));

    pub const fn new(dataver: Dataver, store: &'static TlsStore) -> Self {
        Self { dataver, store }
    }
}

fn write_endpoint<P: TLVBuilderParent>(b: client::TLSEndpointStructBuilder<P>, e: &TlsEndpoint) -> Result<P, Error> {
    b.endpoint_id(e.id)?
        .hostname(OctetStr::new(&e.hostname))?
        .port(e.port)?
        .caid(e.caid)?
        .ccdid(Nullable::new(e.ccdid))?
        .reference_count(e.refs)?
        .fabric_index(Some(e.fabric))?
        .end()
}

/// Fails with a TLS Client Management status code (`StatusCodeEnum`).
fn cluster_failure(ctx: &impl InvokeContext, code: client::StatusCodeEnum) -> Error {
    ctx.cmd().set_cluster_status(NonZeroU8::new(code as u8));
    err(ErrorCode::Failure)
}

impl client::ClusterAsyncHandler for TlsClientHandler {
    const CLUSTER: Cluster<'static> = Self::CLUSTER;

    fn dataver(&self) -> u32 {
        self.dataver.get()
    }

    fn dataver_changed(&self) {
        self.dataver.changed();
    }

    async fn max_provisioned(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(MAX_ENDPOINTS)
    }

    async fn provisioned_endpoints<P: TLVBuilderParent>(
        &self,
        ctx: impl ReadContext,
        builder: ArrayAttributeRead<client::TLSEndpointStructArrayBuilder<P>, client::TLSEndpointStructBuilder<P>>,
    ) -> Result<P, Error> {
        let attr = ctx.attr();
        let rows: Vec<TlsEndpoint> =
            self.store.with(false, |d| d.endpoints.iter().filter(|e| !attr.fab_filter || e.fabric == attr.fab_idx).cloned().collect());
        match builder {
            ArrayAttributeRead::ReadAll(mut b) => {
                for e in &rows {
                    b = write_endpoint(b.push()?, e)?;
                }
                b.end()
            }
            ArrayAttributeRead::ReadOne(i, b) => write_endpoint(b, rows.get(i as usize).ok_or(err(ErrorCode::ConstraintError))?),
            ArrayAttributeRead::ReadNone(b) => b.end(),
        }
    }

    async fn handle_provision_endpoint<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: client::ProvisionEndpointRequest<'_>,
        response: client::ProvisionEndpointResponseBuilder<P>,
    ) -> Result<P, Error> {
        let fabric = ctx.cmd().fab_idx;
        let hostname = request.hostname()?.0.to_vec();
        let port = request.port()?;
        let caid = request.caid()?;
        let ccdid = request.ccdid()?.into_option();
        let endpoint_id = request.endpoint_id()?.into_option();
        if hostname.len() < 4 || hostname.len() > 253 || caid > MAX_ID {
            return Err(err(ErrorCode::ConstraintError));
        }
        enum Fail {
            Status(ErrorCode),
            Cluster(client::StatusCodeEnum),
        }
        let r = self.store.with(true, |d| {
            if !d.roots.iter().any(|r| r.fabric == fabric && r.caid == caid) {
                return Err(Fail::Cluster(client::StatusCodeEnum::RootCertificateNotFound));
            }
            if let Some(c) = ccdid
                && !d.clients.iter().any(|x| x.fabric == fabric && x.ccdid == c)
            {
                return Err(Fail::Cluster(client::StatusCodeEnum::ClientCertificateNotFound));
            }
            if d.endpoints
                .iter()
                .any(|e| e.fabric == fabric && e.hostname == hostname && e.port == port && endpoint_id != Some(e.id))
            {
                return Err(Fail::Cluster(client::StatusCodeEnum::EndpointAlreadyInstalled));
            }
            let id = match endpoint_id {
                None => {
                    if d.endpoints.iter().filter(|e| e.fabric == fabric).count() >= MAX_ENDPOINTS as usize {
                        return Err(Fail::Status(ErrorCode::ResourceExhausted));
                    }
                    let id = free_id(d.endpoints.iter().filter(|e| e.fabric == fabric).map(|e| e.id)).ok_or(Fail::Status(ErrorCode::ResourceExhausted))?;
                    d.endpoints.push(TlsEndpoint { fabric, id, hostname: hostname.clone(), port, caid, ccdid, refs: 0 });
                    id
                }
                Some(id) => {
                    let e = d.endpoints.iter_mut().find(|e| e.fabric == fabric && e.id == id).ok_or(Fail::Status(ErrorCode::NotFound))?;
                    e.hostname = hostname.clone();
                    e.port = port;
                    e.caid = caid;
                    e.ccdid = ccdid;
                    id
                }
            };
            Ok(id)
        });
        let id = match r {
            Ok(id) => id,
            Err(Fail::Status(c)) => return Err(err(c)),
            Err(Fail::Cluster(c)) => return Err(cluster_failure(&ctx, c)),
        };
        log::info!("umfula-matter: TLS endpoint {id} = {}:{port} (fabric {fabric})", String::from_utf8_lossy(&hostname));
        ctx.notify_own_attr_changed(client::AttributeId::ProvisionedEndpoints as _);
        response.endpoint_id(id)?.end()
    }

    async fn handle_find_endpoint<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: client::FindEndpointRequest<'_>,
        response: client::FindEndpointResponseBuilder<P>,
    ) -> Result<P, Error> {
        let fabric = ctx.cmd().fab_idx;
        let id = request.endpoint_id()?;
        if id > MAX_ID {
            return Err(err(ErrorCode::ConstraintError));
        }
        let e = self.store.with(false, |d| d.endpoints.iter().find(|e| e.fabric == fabric && e.id == id).cloned());
        let e = e.ok_or(err(ErrorCode::NotFound))?;
        write_endpoint(response.endpoint()?, &e)?.end()
    }

    async fn handle_remove_endpoint(&self, ctx: impl InvokeContext, request: client::RemoveEndpointRequest<'_>) -> Result<(), Error> {
        let fabric = ctx.cmd().fab_idx;
        let id = request.endpoint_id()?;
        if id > MAX_ID {
            return Err(err(ErrorCode::ConstraintError));
        }
        self.store
            .with(true, |d| {
                let e = d.endpoints.iter().find(|e| e.fabric == fabric && e.id == id).ok_or(ErrorCode::NotFound)?;
                if e.refs > 0 {
                    return Err(ErrorCode::InvalidInState);
                }
                d.endpoints.retain(|e| !(e.fabric == fabric && e.id == id));
                Ok(())
            })
            .map_err(err)?;
        ctx.notify_own_attr_changed(client::AttributeId::ProvisionedEndpoints as _);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_fill_gaps() {
        assert_eq!(free_id([].into_iter()), Some(0));
        assert_eq!(free_id([0, 1, 3].into_iter()), Some(2));
        assert_eq!(free_id([1, 2].into_iter()), Some(0));
    }

    #[test]
    fn csr_and_signature_verify() {
        use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
        let key = new_key().unwrap();
        let nonce = [7u8; 32];
        let (csr, sig) = csr_and_nonce_signature(&key, &nonce).unwrap();
        assert_eq!(sig.len(), 64);
        use x509_parser::prelude::FromDer;
        let (_, req) = x509_parser::certification_request::X509CertificationRequest::from_der(&csr).unwrap();
        let point = req.certification_request_info.subject_pki.subject_public_key.data.to_vec();
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &point).verify(&nonce, &sig).unwrap();
    }
}
