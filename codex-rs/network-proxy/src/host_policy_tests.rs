//! Verify DNS authorization ordering and mandatory checks after approval.

use super::*;
use crate::config::NetworkProxyConfig;
use crate::runtime::network_proxy_state_for_policy;
use pretty_assertions::assert_eq;
use std::cell::Cell;

#[tokio::test]
async fn unapproved_hosts_do_not_trigger_dns() {
    for allowed in [vec![], vec!["allowed.example".to_string()]] {
        let mut config = NetworkProxyConfig::default();
        config.set_allowed_domains(allowed);
        let state = network_proxy_state_for_policy(config);
        let lookups = Cell::new(0);
        let decision = state
            .host_blocked_with_lookup(
                "payload.unapproved.example",
                /*port*/ 443,
                /*allow_local_binding*/ None,
                HostAuthorization::RequireAllowlist,
                |_host, _port| {
                    lookups.set(lookups.get() + 1);
                    async { Ok(vec!["93.184.215.14:443".parse().unwrap()]) }
                },
            )
            .await
            .unwrap();
        assert_eq!(
            (decision, lookups.get()),
            (HostBlockDecision::Blocked(HostBlockReason::NotAllowed), 0),
            "rejecting an unapproved hostname must not disclose it to DNS",
        );
    }
    // Approval permits DNS, but must still reject private resolution.
    let state = network_proxy_state_for_policy(NetworkProxyConfig::default());
    let decision = state
        .host_blocked_with_lookup(
            "approved.example",
            /*port*/ 443,
            /*allow_local_binding*/ None,
            HostAuthorization::Approved,
            |_host, _port| async { Ok(vec!["10.0.0.1:443".parse().unwrap()]) },
        )
        .await
        .unwrap();
    assert_eq!(
        decision,
        HostBlockDecision::Blocked(HostBlockReason::NotAllowedLocal)
    );
}
