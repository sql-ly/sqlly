//! Cloud sign-in, provided by the program that uses this crate.
//!
//! The AWS and Google credential code lives in `sqlly-services`, which depends
//! on this crate, so it is handed in here once instead of being linked.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;

use crate::StoreError;

/// Whose AWS credentials sign a request.
#[derive(Clone, Copy)]
pub enum AwsIdentity<'a> {
    Keys {
        access_key_id: &'a str,
        secret_access_key: &'a str,
    },
    /// A named profile, or the default credential chain.
    Profile(Option<&'a str>),
}

/// One AWS request. The body sent must be byte for byte the body signed.
#[derive(Clone, Copy)]
pub struct AwsCall<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: &'a [u8],
    pub service: &'a str,
    pub region: &'a str,
}

#[async_trait]
pub trait CloudSignIn: Send + Sync {
    /// The SigV4 headers to add to `call`.
    async fn sign_aws(
        &self,
        identity: AwsIdentity<'_>,
        call: AwsCall<'_>,
    ) -> Result<Vec<(String, String)>, StoreError>;

    /// An access token from Application Default Credentials.
    async fn google_token(&self, scope: &str) -> Result<String, StoreError>;
}

static SIGN_IN: OnceLock<Arc<dyn CloudSignIn>> = OnceLock::new();

/// Set the sign-in every store uses. The first call wins.
pub fn install(sign_in: Arc<dyn CloudSignIn>) {
    let _ = SIGN_IN.set(sign_in);
}

pub(crate) fn sign_in() -> Result<Arc<dyn CloudSignIn>, StoreError> {
    SIGN_IN
        .get()
        .cloned()
        .ok_or_else(|| StoreError::SignIn("cloud sign-in is not set up in this program".into()))
}
