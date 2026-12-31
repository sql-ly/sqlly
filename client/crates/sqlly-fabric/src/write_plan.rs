//! Changes to Fabric, described before they are sent.
//!
//! A panel or command builds a [`WritePlan`], shows its target, effects and
//! risk, and sends it only after the user confirmed exactly that plan:
//! [`FabricClient::send_write`] takes a [`ConfirmedWrite`], which only
//! [`WritePlan::confirm`] makes. A write is sent once and never retried.

use crate::plane::Plane;
use crate::rest::{ApiError, FabricClient, FabricTransport, HttpReply, Method, Sleeper, classify};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum WriteRisk {
    /// Starts work that can be repeated or stopped, such as a job run.
    Low,
    /// Changes shared state that can be changed back.
    Medium,
    /// Can lose data or stop other people's work.
    High,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WritePlan {
    /// Stable id of the operation, for logs and tests; never shown.
    pub operation: &'static str,
    pub plane: Plane,
    pub method: Method,
    pub url: String,
    /// JSON body; `None` sends an empty body.
    pub body: Option<String>,
    /// The name of what changes, as the user knows it. High-risk plans are
    /// confirmed by typing it.
    pub target: String,
    pub risk: WriteRisk,
}

/// A plan the user confirmed.
#[derive(Debug)]
pub struct ConfirmedWrite(WritePlan);

/// How the user confirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Confirmation {
    /// Pressed the confirming button, or passed `--yes`.
    Accepted,
    /// Typed the target's name.
    TypedTarget(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmError {
    /// A high-risk plan needs the target's name typed.
    NameRequired,
    NameMismatch,
}

impl WritePlan {
    pub fn needs_typed_target(&self) -> bool {
        self.risk == WriteRisk::High
    }

    pub fn confirm(self, how: &Confirmation) -> Result<ConfirmedWrite, ConfirmError> {
        match how {
            // An empty name typed for a target without a name confirms nothing.
            Confirmation::TypedTarget(name) if name.trim().is_empty() => {
                Err(ConfirmError::NameRequired)
            }
            Confirmation::TypedTarget(name) if name.trim() == self.target.trim() => {
                Ok(ConfirmedWrite(self))
            }
            Confirmation::TypedTarget(_) => Err(ConfirmError::NameMismatch),
            Confirmation::Accepted if self.needs_typed_target() => Err(ConfirmError::NameRequired),
            Confirmation::Accepted => Ok(ConfirmedWrite(self)),
        }
    }
}

impl ConfirmedWrite {
    pub fn plan(&self) -> &WritePlan {
        &self.0
    }
}

/// What the service answered to a change it took on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcceptedWrite {
    pub status: u16,
    /// Where the started work can be looked up. Not checked: compare its
    /// host before sending a token there.
    pub location: Option<String>,
    pub request_id: Option<String>,
    pub body: String,
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// Sends a confirmed change once and waits for its long-running
    /// operation to end. Only for calls whose 202 names a Fabric operation,
    /// such as Git and deployment. Returns the reply body when there is one.
    ///
    /// Once Fabric accepted the change, an error never reads like a refusal:
    /// it is `OperationFailed`, `OperationPending`, or `InvalidResponse` when
    /// the outcome could not be read.
    pub async fn send_write(&self, write: ConfirmedWrite) -> Result<Option<String>, ApiError> {
        let reply = self.send_confirmed(write).await?;
        classify(&reply)?;
        let header = |name: &str| {
            reply
                .header(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        if reply.status == 202 && header("Location").is_none() {
            return Err(ApiError::OperationPending {
                operation_id: header("x-ms-operation-id"),
            });
        }
        self.finish_write(reply).await.map_err(|e| match e {
            ApiError::OperationFailed { .. } | ApiError::OperationPending { .. } => e,
            e => ApiError::InvalidResponse(format!(
                "Fabric accepted the change, but its outcome could not be read: {e}"
            )),
        })
    }

    /// Sends a confirmed change once and returns as soon as the service took
    /// it. For job runs, model refreshes and Azure resource changes: their
    /// `Location` is the started work itself, which can run for hours and
    /// does not answer like a Fabric operation.
    pub async fn send_write_once(&self, write: ConfirmedWrite) -> Result<AcceptedWrite, ApiError> {
        let reply = self.send_confirmed(write).await?;
        classify(&reply)?;
        let header = |name: &str| reply.header(name).map(|v| v.trim().to_string());
        Ok(AcceptedWrite {
            status: reply.status,
            location: header("Location"),
            request_id: header("x-ms-request-id"),
            body: reply.body.clone(),
        })
    }

    /// The client must have been built for the plan's plane
    /// ([`FabricClient::for_plane`]), so the token never reaches another
    /// service.
    async fn send_confirmed(&self, write: ConfirmedWrite) -> Result<HttpReply, ApiError> {
        let WritePlan {
            method, url, body, ..
        } = write.0;
        if method == Method::Get || !self.is_own_url(&url) {
            return Err(ApiError::UntrustedUrl(url));
        }
        self.send_with(method, &url, body).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devops::may_have_been_applied;
    use crate::test_support::{FakeTransport, NoSleep, reply, reply_h, run};

    fn plan(risk: WriteRisk) -> WritePlan {
        WritePlan {
            operation: "test",
            plane: Plane::Fabric,
            method: Method::Post,
            url: format!("{}/workspaces/w", Plane::Fabric.base_url()),
            body: None,
            target: "Sales".into(),
            risk,
        }
    }

    #[test]
    fn a_high_risk_plan_needs_its_target_typed() {
        assert!(
            plan(WriteRisk::Medium)
                .confirm(&Confirmation::Accepted)
                .is_ok()
        );
        assert_eq!(
            plan(WriteRisk::High).confirm(&Confirmation::Accepted).err(),
            Some(ConfirmError::NameRequired)
        );
        assert_eq!(
            plan(WriteRisk::High)
                .confirm(&Confirmation::TypedTarget("sales".into()))
                .err(),
            Some(ConfirmError::NameMismatch)
        );
        assert!(
            plan(WriteRisk::High)
                .confirm(&Confirmation::TypedTarget(" Sales ".into()))
                .is_ok()
        );
    }

    #[test]
    fn a_target_without_a_name_is_not_confirmed_by_typing_nothing() {
        let mut nameless = plan(WriteRisk::High);
        nameless.target = String::new();
        assert_eq!(
            nameless
                .confirm(&Confirmation::TypedTarget(" ".into()))
                .err(),
            Some(ConfirmError::NameRequired)
        );
    }

    fn confirmed() -> ConfirmedWrite {
        plan(WriteRisk::Low)
            .confirm(&Confirmation::Accepted)
            .unwrap()
    }

    const OPERATION: &str = "https://api.fabric.microsoft.com/v1/operations/op1";

    #[test]
    fn an_accepted_change_whose_outcome_is_unreadable_is_not_called_refused() {
        for poll in [401, 403, 404] {
            let t = FakeTransport::new(vec![
                reply_h(202, &[("Location", OPERATION)], ""),
                reply(poll, ""),
            ]);
            let client = FabricClient::new(&t, &NoSleep, "tok");
            let error = run(client.send_write(confirmed())).unwrap_err();
            assert!(may_have_been_applied(&error), "{poll}: {error:?}");
        }
        let t = FakeTransport::new(vec![reply_h(
            202,
            &[("Location", "https://evil.example/v1/operations/op1")],
            "",
        )]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let error = run(client.send_write(confirmed())).unwrap_err();
        assert!(may_have_been_applied(&error), "{error:?}");
        assert_eq!(t.requests().len(), 1);
    }

    #[test]
    fn a_refused_change_and_a_failed_operation_keep_their_error() {
        let t = FakeTransport::always(reply(403, ""));
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert!(matches!(
            run(client.send_write(confirmed())),
            Err(ApiError::Forbidden { .. })
        ));
        let t = FakeTransport::new(vec![
            reply_h(202, &[("Location", OPERATION)], ""),
            reply(200, r#"{"status":"Failed","error":{"message":"no"}}"#),
        ]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert!(matches!(
            run(client.send_write(confirmed())),
            Err(ApiError::OperationFailed { .. })
        ));
    }

    #[test]
    fn a_change_that_runs_long_is_followed_to_its_end() {
        let mut replies = vec![reply_h(202, &[("Location", OPERATION)], "")];
        replies.extend((0..100).map(|_| reply(200, r#"{"status":"Running"}"#)));
        replies.push(reply(200, r#"{"status":"Succeeded"}"#));
        let t = FakeTransport::new(replies);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert_eq!(run(client.send_write(confirmed())), Ok(None));
    }

    #[test]
    fn an_operation_that_cannot_be_followed_is_not_reported_as_done() {
        let t = FakeTransport::always(reply_h(202, &[("x-ms-operation-id", "op1")], ""));
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert_eq!(
            run(client.send_write(confirmed())),
            Err(ApiError::OperationPending {
                operation_id: Some("op1".into())
            })
        );
    }

    #[test]
    fn a_change_sent_once_is_not_polled_and_its_failure_is_reported() {
        let t = FakeTransport::always(reply_h(
            202,
            &[("Location", OPERATION), ("x-ms-request-id", "r1")],
            "",
        ));
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let accepted = run(client.send_write_once(confirmed())).unwrap();
        assert_eq!(accepted.status, 202);
        assert_eq!(accepted.location.as_deref(), Some(OPERATION));
        assert_eq!(accepted.request_id.as_deref(), Some("r1"));
        assert_eq!(t.requests().len(), 1);

        let t = FakeTransport::always(reply(500, ""));
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert!(matches!(
            run(client.send_write_once(confirmed())),
            Err(ApiError::Http { status: 500, .. })
        ));
        assert_eq!(t.requests().len(), 1);
    }

    #[test]
    fn a_change_for_another_host_is_never_sent() {
        let t = FakeTransport::always(reply(200, ""));
        // A Power BI client must not send a Fabric plan, nor any client a
        // plan for a host that is no Microsoft service.
        let client = FabricClient::for_plane(Plane::PowerBi, &t, &NoSleep, "tok");
        assert!(matches!(
            run(client.send_write_once(confirmed())),
            Err(ApiError::UntrustedUrl(_))
        ));
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let mut elsewhere = plan(WriteRisk::Low);
        elsewhere.url = "https://api.fabric.microsoft.com.evil.example/v1/x".into();
        let elsewhere = elsewhere.confirm(&Confirmation::Accepted).unwrap();
        assert!(matches!(
            run(client.send_write_once(elsewhere)),
            Err(ApiError::UntrustedUrl(_))
        ));
        assert!(t.requests().is_empty());
    }
}
