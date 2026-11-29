//! Guards the public API that the private `muster-cloud` service imports.
//! If this stops compiling, the private repo breaks on its next rev bump.
//! Keep this list in step with every `muster::` path the service uses.

// Used by the private muster-cloud service.
#[allow(unused_imports)]
use muster::broker::{
    services, Approval, ApprovalStore, AuditSink, Broker, BrokerError, CredentialResolver,
    FetchEvent, FetchRequest, FetchResponse, IdentityStatus, IdentityStore, Inbound, Limits,
    Outbound, Outcome, PolicyStore, Transport, TransportError,
};
#[allow(unused_imports)]
use muster::cloud_protocol::{self, SignedRequestV1};
#[allow(unused_imports)]
use muster::connections::{
    self, credential_for, disconnect, oauth, AppCredentials, Catalog, ConnectionEvents,
    Connections, MemoryTokenStore, OAuthApp, ProviderSpec, TokenRecord, TokenStatus, TokenStore,
};
#[allow(unused_imports)]
use muster::fleet::EnrollmentRequest;
#[allow(unused_imports)]
use muster::fleet_state::{
    seal, signer_sets, verify_against, FleetState, TrustAnchor, Verification, VerifyOptions,
};
#[allow(unused_imports)]
use muster::manifest::{
    FetchRule, Machine, Manifest, Member, MemberStatus, Role, SecretPolicy, TeamConfig,
};
#[allow(unused_imports)]
use muster::signing::{parse_public, verify, Signer};

#[test]
fn cloud_api_surface_is_public() {
    let _ = cloud_protocol::PROTOCOL_VERSION;
    let _ = (seal, signer_sets, verify_against, parse_public, verify);
    let _ = std::any::type_name::<(Signer, Manifest, EnrollmentRequest, SignedRequestV1)>();
    let _ = std::any::type_name::<(FleetState, TrustAnchor, Verification, VerifyOptions)>();
    let _ = std::any::type_name::<(Machine, Member, MemberStatus, Role, TeamConfig)>();
    // OAuth connections: Cloud plugs its PostgreSQL token store and managed
    // apps into the same refresh logic.
    let _ = (credential_for, disconnect, connections::state_of);
    let _ = (
        oauth::authorization_request,
        oauth::exchange_code,
        oauth::refresh,
        oauth::revoke,
    );
    let _ = std::any::type_name::<(Catalog, ProviderSpec, OAuthApp, TokenRecord, TokenStatus)>();
    let _ = std::any::type_name::<(Connections<'static>, MemoryTokenStore)>();
    fn implementable<T: TokenStore + AppCredentials + ConnectionEvents + ?Sized>() {}
    let _ = implementable::<Dummy>;
    let _ = std::any::type_name::<(SecretPolicy, FetchRule, Broker<'static>, BrokerError)>();
    let _ = std::any::type_name::<(Approval, IdentityStatus, FetchEvent, Outcome, Limits)>();
    let _ = std::any::type_name::<(
        FetchRequest,
        FetchResponse,
        Outbound,
        Inbound,
        TransportError,
    )>();
    let _ = std::any::type_name::<(
        &dyn PolicyStore,
        &dyn IdentityStore,
        &dyn ApprovalStore,
        &dyn AuditSink,
        &dyn CredentialResolver,
        &dyn Transport,
    )>();
    let _ = (services::find, services::SERVICES);
}

struct Dummy;
impl TokenStore for Dummy {
    fn load(&self, _: &str) -> Result<Option<TokenRecord>, muster::errors::MusterError> {
        Ok(None)
    }
    fn save(&self, _: &TokenRecord) -> Result<(), muster::errors::MusterError> {
        Ok(())
    }
    fn delete(&self, _: &str) -> Result<bool, muster::errors::MusterError> {
        Ok(false)
    }
    fn list(&self) -> Result<Vec<String>, muster::errors::MusterError> {
        Ok(Vec::new())
    }
    fn lock(
        &self,
        _: &str,
    ) -> Result<Box<dyn connections::store::LockGuard + '_>, muster::errors::MusterError> {
        Ok(Box::new(()))
    }
}
impl AppCredentials for Dummy {
    fn app(&self, _: &str) -> Result<OAuthApp, muster::errors::MusterError> {
        Err(muster::errors::MusterError::Usage("none".into()))
    }
}
impl ConnectionEvents for Dummy {
    fn record(&self, _: &str, _: &str) -> Result<(), muster::errors::MusterError> {
        Ok(())
    }
}
