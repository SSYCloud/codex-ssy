//! Exercises policy on AWS SDK HTTP and the SDK's credential selection.

use crate::AwsAuthError::Policy;
use crate::*;
use aws_config::provider_config::ProviderConfig;
use codex_http_client::DestinationPolicy;
use codex_http_client::NetworkPolicyDenied::Revoked;
use pretty_assertions::assert_eq;
use std::error::Error;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::time::timeout;

#[tokio::test]
async fn real_imds_credentials_stop_after_policy_revocation() -> Result<(), Box<dyn Error>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let controller = codex_http_client::NetworkPolicyController::default();
    let policy = controller.policy();
    let factory = codex_http_client::HttpClientFactory::new(
        codex_http_client::OutboundProxyPolicy::ReqwestDefault,
    )
    .with_network_policy(policy.clone().for_current_account());
    let http_client = crate::transport::http_client(factory);
    let imds_client = aws_config::imds::Client::builder()
        .configure(&ProviderConfig::default().with_http_client(http_client))
        .endpoint(format!("http://{}", listener.local_addr()?))
        .unwrap()
        .build();
    let credentials_provider = aws_config::imds::credentials::ImdsCredentialsProvider::builder()
        .profile("test-role")
        .imds_client(imds_client.clone())
        .build();
    let context = AwsAuthContext {
        network_policy: policy.clone().for_current_account(),
        credentials_provider: SharedCredentialsProvider::new(credentials_provider),
        region: "us-east-1".into(),
        service: "bedrock".into(),
    };
    let request = crate::tests::test_request();
    let server = async {
        let mut credentials_sent = false;
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                headers.push(socket.read_u8().await?);
            }
            let body = if headers.starts_with(b"PUT /latest/api/token ") {
                "test-token"
            } else if credentials_sent {
                return Ok::<_, std::io::Error>(socket);
            } else {
                credentials_sent = true;
                r#"{"Code":"Success","AccessKeyId":"test-key","SecretAccessKey":"test-secret","Token":"test-session","Expiration":"2099-01-01T00:00:00Z"}"#
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nx-aws-ec2-metadata-token-ttl-seconds: 21600\r\nConnection: close\r\n\r\n{body}"
            );
            socket.write_all(response.as_bytes()).await?;
        }
    };
    controller.publish(policy.revision(), DestinationPolicy::Unrestricted);
    let signing = async {
        context.sign(request.clone()).await.unwrap();
        context.sign(request.clone()).await
    };
    tokio::pin!(signing);
    let timeout_duration = std::time::Duration::from_secs(/*secs*/ 5);
    let mut socket = tokio::select! {
        result = &mut signing => panic!("signing finished before revocation: {result:?}"),
        socket = timeout(timeout_duration, server) => socket??,
    };
    let restricted = DestinationPolicy::Restricted {
        allowed_hosts: Default::default(),
    };
    controller.publish(policy.revision(), restricted);
    let revoked = timeout(timeout_duration, signing).await?;
    assert!(matches!(revoked, Err(Policy(Revoked))));
    assert_eq!(timeout(timeout_duration, socket.read(&mut [0])).await??, 0);
    // The model remains allowed while metadata traffic is denied before connecting.
    controller.publish(
        policy.revision(),
        DestinationPolicy::Restricted {
            allowed_hosts: ["bedrock-runtime.us-east-1.amazonaws.com".to_string()].into(),
        },
    );
    context.sign(request.clone()).await?;
    let fresh = AwsAuthContext {
        credentials_provider: SharedCredentialsProvider::new(
            aws_config::imds::credentials::ImdsCredentialsProvider::builder()
                .profile("test-role")
                .imds_client(imds_client)
                .build(),
        ),
        ..context.clone()
    };
    let denied = fresh.sign(request.clone()).await;
    assert!(
        matches!(
            &denied,
            Err(Policy(codex_http_client::NetworkPolicyDenied::Destination))
        ),
        "{denied:?}"
    );
    assert!(
        timeout(
            std::time::Duration::from_millis(/*millis*/ 100),
            listener.accept()
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn allowlisted_static_keys_send_sigv4_and_denied_destination_sends_nothing()
-> Result<(), Box<dyn Error>> {
    codex_utils_rustls_provider::ensure_rustls_crypto_provider();
    let certificate = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()])?;
    let trust = codex_http_client::HttpClientTlsConfig::default()
        .with_root_certificate_pem(certificate.cert.pem().as_bytes())?;
    let tls = tokio_rustls::TlsAcceptor::from(Arc::new(
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.cert.der().clone()],
                certificate.signing_key.into(),
            )?,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("https://{}/v1/responses", listener.local_addr()?);
    let controller = codex_http_client::NetworkPolicyController::default();
    let policy = controller.policy();
    controller.publish(
        policy.revision(),
        DestinationPolicy::Restricted {
            allowed_hosts: ["127.0.0.1".to_string()].into(),
        },
    );
    let factory = codex_http_client::HttpClientFactory::new(
        codex_http_client::OutboundProxyPolicy::ReqwestDefault,
    )
    .with_network_policy(policy.for_current_account());
    let context = AwsAuthContext::load_with_access_keys(
        AwsAuthConfig {
            profile: Some("unused-profile".into()),
            region: Some("us-east-1".into()),
            service: "bedrock".into(),
        },
        AwsAccessKeys {
            access_key_id: "static-key".into(),
            secret_access_key: "static-secret".into(),
            session_token: None,
        },
        factory.clone(),
    )
    .await?;
    let request = AwsRequestToSign {
        url: url.clone(),
        ..crate::tests::test_request()
    };
    let signed = context.sign(request.clone()).await?;
    let client = codex_http_client::HttpClientBuilder::new().build_with_tls(
        &factory,
        codex_http_client::ClientRouteClass::Api,
        trust,
    );
    let server = async {
        let (socket, _) = listener.accept().await?;
        let mut socket = tls.accept(socket).await?;
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            headers.push(socket.read_u8().await?);
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await?;
        Ok::<_, Box<dyn Error>>(String::from_utf8(headers)?)
    };
    let (response, headers) = tokio::join!(
        client
            .post(&signed.url)
            .headers(signed.headers)
            .body(request.body.clone())
            .send(),
        server
    );
    assert!(response?.status().is_success());
    assert!(headers?.contains("Credential=static-key/"));
    controller.publish(
        controller.policy().revision(),
        DestinationPolicy::Restricted {
            allowed_hosts: Default::default(),
        },
    );
    assert!(matches!(
        context.sign(request).await,
        Err(Policy(codex_http_client::NetworkPolicyDenied::Destination))
    ));
    assert!(
        timeout(
            std::time::Duration::from_millis(/*millis*/ 100),
            listener.accept()
        )
        .await
        .is_err()
    );
    Ok(())
}
