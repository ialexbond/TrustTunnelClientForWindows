//! The TLS library behind the app's own requests: updates, checks, lists. A request says in the open
//! which algorithms it knows, so what is offered here is what an observer reads.

use std::sync::Arc;

use tokio_rustls::rustls::crypto::{aws_lc_rs, CryptoProvider};
use tokio_rustls::rustls::SignatureScheme;

/// The provider of this process. The first one stays, and reqwest takes it as well, so the app asks
/// for it before its first request.
pub(crate) fn provider() -> Arc<CryptoProvider> {
    let _ = without_new_signatures(aws_lc_rs::default_provider()).install_default();
    CryptoProvider::get_default()
        .expect("installed above")
        .clone()
}

/// The library offers post-quantum signatures at the end of its list now. The app did without them
/// before, and leaving them out keeps the look its requests had.
fn without_new_signatures(mut provider: CryptoProvider) -> CryptoProvider {
    let offered = &mut provider.signature_verification_algorithms.mapping;
    let new = [
        SignatureScheme::ML_DSA_44,
        SignatureScheme::ML_DSA_65,
        SignatureScheme::ML_DSA_87,
    ];
    if let Some(end) = offered.iter().position(|(scheme, _)| new.contains(scheme)) {
        *offered = &offered[..end];
    }
    provider
}
