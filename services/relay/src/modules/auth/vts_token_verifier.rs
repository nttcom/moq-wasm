use std::time::SystemTime;

use async_trait::async_trait;
use auth_token::{ClaimPolicy, VtsClient, VtsVerifyError};

use crate::modules::auth::{
    token_claims::build_verified_token,
    token_verifier::{TokenVerifier, VerifyError},
    verified_token::VerifiedToken,
};

pub(crate) struct VtsTokenVerifier {
    client: VtsClient,
    claim_policy: ClaimPolicy,
}

impl VtsTokenVerifier {
    pub(crate) fn new(verify_url: String, claim_policy: ClaimPolicy) -> anyhow::Result<Self> {
        Ok(Self {
            client: VtsClient::new(verify_url),
            claim_policy,
        })
    }
}

#[async_trait]
impl TokenVerifier for VtsTokenVerifier {
    #[tracing::instrument(
        name = "relay.vts.verify",
        skip_all,
        fields(outcome = tracing::field::Empty)
    )]
    async fn verify(&self, token: &str) -> Result<VerifiedToken, VerifyError> {
        let result = self.request_verification(token).await;
        tracing::Span::current().record("outcome", outcome(&result));
        result
    }
}

impl VtsTokenVerifier {
    async fn request_verification(&self, token: &str) -> Result<VerifiedToken, VerifyError> {
        let signed = self
            .client
            .verify(token)
            .await
            .map_err(|error| match error {
                VtsVerifyError::Unauthorized(reason) => VerifyError::Unauthorized(reason),
                other => VerifyError::Unavailable(other.into()),
            })?;
        build_verified_token(signed, self.claim_policy, SystemTime::now())
            .map_err(|reason| VerifyError::Unauthorized(reason.to_string()))
    }
}

fn outcome(result: &Result<VerifiedToken, VerifyError>) -> &'static str {
    match result {
        Ok(_) => "verified",
        Err(VerifyError::Unauthorized(_)) => "unauthorized",
        Err(VerifyError::Unavailable(_)) => "unavailable",
    }
}

#[cfg(test)]
mod tests {
    use auth_token::ClaimPolicy;
    use http_server::testing::StubServer;
    use opentelemetry::{global, trace::TracerProvider as _};
    use opentelemetry_sdk::{propagation::TraceContextPropagator, trace::SdkTracerProvider};
    use tracing::Instrument;
    use tracing_subscriber::layer::SubscriberExt;

    use super::{VtsTokenVerifier, outcome};
    use crate::modules::auth::{
        token_verifier::{TokenVerifier, VerifyError},
        verified_token::VerifiedToken,
    };

    #[tokio::test]
    async fn the_request_to_the_vts_carries_the_trace_of_the_verification() {
        // Arrange
        global::set_text_map_propagator(TraceContextPropagator::new());
        let provider = SdkTracerProvider::builder().build();
        let _default = telemetry_otlp::testing::set_default(
            tracing_subscriber::registry()
                .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test"))),
        );
        let vts = StubServer::run(200u16.try_into().unwrap(), "{}").await;
        let verifier =
            VtsTokenVerifier::new(vts.url().to_string(), ClaimPolicy::default()).unwrap();
        let caller = tracing::info_span!("caller");
        let caller_traceparent = caller
            .in_scope(telemetry_otlp::current_traceparent)
            .unwrap();
        let trace_id = caller_traceparent.split('-').nth(1).unwrap();

        // Act
        let _ = verifier.verify("jwt").instrument(caller).await;

        // Assert
        let headers = &vts.requests()[0].headers;
        let traceparent = headers["traceparent"].to_str().unwrap();
        assert_eq!(traceparent.split('-').nth(1), Some(trace_id));
        assert_eq!(headers["x-original-traceparent"], headers["traceparent"]);
    }

    #[test]
    fn outcome_names_each_verification_result() {
        // Arrange
        let verified = Ok(VerifiedToken::full_access());
        let rejected = Err(VerifyError::Unauthorized("token expired".to_string()));
        let unreachable = Err(VerifyError::Unavailable(anyhow::anyhow!(
            "connection refused"
        )));

        // Act / Assert
        assert_eq!(outcome(&verified), "verified");
        assert_eq!(outcome(&rejected), "unauthorized");
        assert_eq!(outcome(&unreachable), "unavailable");
    }
}
