//! AWS and Google sign-in for the document stores in `sqlly-docstore`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use aws_credential_types::Credentials;
use sqlly_docstore::StoreError;
use sqlly_docstore::cloud::{AwsCall, AwsIdentity, CloudSignIn};
use tokio::sync::Mutex;

use super::aws::{self, ApiRequest};
use super::{CloudAuthError, CloudToken, gcp};

/// Renew a credential this long before it ends.
const SKEW: Duration = Duration::from_secs(120);
/// Credentials without an end are read again after this, so an edited AWS
/// profile is noticed.
const RECHECK: Duration = Duration::from_secs(300);

/// Give the document stores this program's AWS and Google sign-in. Call it
/// before opening one; later calls change nothing.
pub fn install() {
    sqlly_docstore::cloud::install(Arc::new(LocalSignIn::default()));
}

struct HeldKeys {
    keys: Credentials,
    read_at: SystemTime,
}

impl HeldKeys {
    fn is_fresh(&self, now: SystemTime) -> bool {
        match self.keys.expiry() {
            Some(end) => end > now + SKEW,
            None => now
                .duration_since(self.read_at)
                .is_ok_and(|age| age < RECHECK),
        }
    }
}

#[derive(Default)]
struct LocalSignIn {
    /// By profile name and region. Held while loading, so that one sign-in
    /// answers every request that waits for it.
    aws: Mutex<HashMap<(Option<String>, String), HeldKeys>>,
    google: Mutex<HashMap<String, CloudToken>>,
}

impl LocalSignIn {
    async fn profile_keys(
        &self,
        profile: Option<&str>,
        region: &str,
    ) -> Result<Credentials, StoreError> {
        let slot = (profile.map(str::to_string), region.to_string());
        let mut held = self.aws.lock().await;
        let now = SystemTime::now();
        if let Some(found) = held.get(&slot).filter(|found| found.is_fresh(now)) {
            return Ok(found.keys.clone());
        }
        let keys = aws::load_credentials(region, profile)
            .await
            .map_err(refused)?;
        held.insert(
            slot,
            HeldKeys {
                keys: keys.clone(),
                read_at: now,
            },
        );
        Ok(keys)
    }
}

fn refused(error: CloudAuthError) -> StoreError {
    StoreError::SignIn(error.to_string())
}

#[async_trait]
impl CloudSignIn for LocalSignIn {
    async fn sign_aws(
        &self,
        identity: AwsIdentity<'_>,
        call: AwsCall<'_>,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let keys = match identity {
            AwsIdentity::Keys {
                access_key_id,
                secret_access_key,
            } => Credentials::new(access_key_id, secret_access_key, None, None, "sqlly"),
            AwsIdentity::Profile(name) => self.profile_keys(name, call.region).await?,
        };
        aws::sign_api_request(
            ApiRequest {
                method: call.method,
                url: call.url,
                headers: call.headers,
                body: call.body,
                service: call.service,
                region: call.region,
            },
            &keys,
            SystemTime::now(),
        )
        .map_err(refused)
    }

    async fn google_token(&self, scope: &str) -> Result<String, StoreError> {
        let mut held = self.google.lock().await;
        if let Some(token) = held.get(scope).filter(|token| token.is_fresh(SKEW)) {
            return Ok(token.value.clone());
        }
        let token = gcp::mint_token(&[scope]).await.map_err(refused)?;
        let value = token.value.clone();
        held.insert(scope.to_string(), token);
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_dynamodb_request_is_signed_with_the_given_key() {
        let body = br#"{"TableName":"Music"}"#;
        let headers = LocalSignIn::default()
            .sign_aws(
                AwsIdentity::Keys {
                    access_key_id: "AKIATESTKEY",
                    secret_access_key: "secret",
                },
                AwsCall {
                    method: "POST",
                    url: "https://dynamodb.us-east-1.amazonaws.com/",
                    headers: &[("x-amz-target", "DynamoDB_20120810.Scan")],
                    body,
                    service: "dynamodb",
                    region: "us-east-1",
                },
            )
            .await
            .unwrap();
        let authorization = headers
            .iter()
            .find(|(name, _)| name == "authorization")
            .map(|(_, value)| value.as_str())
            .unwrap();
        assert!(authorization.contains("Credential=AKIATESTKEY/"));
        assert!(authorization.contains("/us-east-1/dynamodb/aws4_request"));
        assert!(authorization.contains("x-amz-target"));
        assert!(!authorization.contains("secret"));
    }

    #[test]
    fn keys_are_read_again_before_they_end() {
        let now = SystemTime::now();
        let held = |expiry| HeldKeys {
            keys: Credentials::new("a", "b", None, expiry, "test"),
            read_at: now,
        };
        assert!(held(Some(now + Duration::from_secs(600))).is_fresh(now));
        assert!(!held(Some(now + Duration::from_secs(60))).is_fresh(now));
        assert!(held(None).is_fresh(now));
        assert!(!held(None).is_fresh(now + Duration::from_secs(301)));
    }
}
