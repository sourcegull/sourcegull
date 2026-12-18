//! Sign-in to a GitLab instance whose private CA is in the system trust store.

use std::sync::Arc;

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use sourcegull_codehost::{CodeHostError, OAuthLoginProvider};
use sourcegull_codehost_gitlab::GitLabOAuth;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, rustls::ServerConfig};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CHILD_URL: &str = "SOURCEGULL_TEST_GITLAB_TLS_CHILD_URL";

fn oauth(url: &str) -> GitLabOAuth {
    GitLabOAuth::new(url, "app", "secret", "https://sourcegull.test").unwrap()
}

#[tokio::test]
async fn sign_in_with_system_ca() {
    // SSL_CERT_FILE is process-wide. Only the child should trust the generated CA.
    if let Ok(url) = std::env::var(CHILD_URL) {
        let app = oauth(&url);
        let token = app.exchange("code", "verifier").await.unwrap();
        let user = app.user_info(&token.access_token).await.unwrap();
        assert_eq!(user.username, "alice");
        assert_eq!(
            app.user_groups(&token.access_token).await.unwrap(),
            ["example"]
        );
        return;
    }

    let server = MockServer::start().await;
    for (verb, endpoint, body) in [
        (
            "POST",
            "/oauth/token",
            serde_json::json!({"access_token": "token"}),
        ),
        (
            "GET",
            "/api/v4/user",
            serde_json::json!({"id": 1, "username": "alice"}),
        ),
        (
            "GET",
            "/api/v4/groups",
            serde_json::json!([{"full_path": "example"}]),
        ),
    ] {
        Mock::given(method(verb))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
    }

    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate().unwrap();
    let bundle = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(bundle.path(), ca.self_signed(&key).unwrap().pem()).unwrap();
    let url = serve_tls(&server, Issuer::new(ca, key)).await;

    assert!(matches!(
        oauth(&url).exchange("code", "verifier").await,
        Err(CodeHostError::Transport(_))
    ));
    let status = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "oauth_tls::sign_in_with_system_ca"])
        .env(CHILD_URL, url)
        .env("SSL_CERT_FILE", bundle.path())
        .env("NO_PROXY", "127.0.0.1")
        .status()
        .await
        .unwrap();
    assert!(status.success());
}

/// Terminate TLS in front of the HTTP mock with a fresh certificate for the loopback address.
async fn serve_tls(server: &MockServer, issuer: Issuer<'_, KeyPair>) -> String {
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec!["127.0.0.1".into()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            key.serialize_der().try_into().unwrap(),
        )
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let upstream = *server.address();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(mut tls) = acceptor.accept(socket).await {
                    let mut http = TcpStream::connect(upstream).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut tls, &mut http).await;
                }
            });
        }
    });
    url
}
