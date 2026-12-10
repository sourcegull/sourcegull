//! A running instance with test repositories and a signed-in user for CLI checks.

use std::collections::HashMap;
use std::sync::Arc;

use sourcegull_authn::{AuthVia, Authenticator, MemorySessionStore, PasswordParams};
use sourcegull_config::{ConfigHandle, SiteConfig};
use sourcegull_db::{Db, migrate};
use sourcegull_services::AppState;
use sourcegull_testutil::TestDb;
use sourcegull_testutil::git::{RepoNode, SourceRepo};
use sourcegull_types::{RepoId, UserId};
use tokio_util::sync::CancellationToken;

pub(super) const WEB: &str = "gitlab.example.com/acme/web";
pub(super) const API: &str = "gitlab.example.com/acme/api";
pub(super) const IGNORED: &str = "gitlab.example.com/acme/ignored";
pub(super) const MIRROR: &str = "github.com/acme/mirror";

pub(super) struct Server {
    _t: TestDb,
    _node: RepoNode,
    _sources: Vec<SourceRepo>,
    pub(super) db: Db,
    pub(super) port: u16,
    pub(super) alice: UserId,
    token: String,
    stop: CancellationToken,
    pub(super) ids: HashMap<&'static str, RepoId>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Server {
    pub(super) async fn start() -> Option<Self> {
        let t = TestDb::new().await?;
        migrate::up(&t.pool).await.unwrap();
        let db = Db::from_pool(t.pool.clone());

        let mut remotes = HashMap::new();
        let mut sources = Vec::new();
        for name in [WEB, API, IGNORED, MIRROR] {
            let s = SourceRepo::new();
            let mut files = vec![("README.md", "# Demo\n"), ("src/main.go", "package main\n")];
            if name == IGNORED {
                files.push((".batchignore", ""));
            }
            s.commit(name, &files);
            if name == WEB {
                s.git(&["checkout", "-q", "-b", "dev"]);
                s.commit("dev", &[("dev.txt", "dev\n")]);
                s.git(&["checkout", "-q", "main"]);
            }
            remotes.insert(name.to_owned(), s.remote());
            sources.push(s);
        }
        let node = RepoNode::start_with(move |r| {
            Ok(remotes
                .get(&r.name)
                .unwrap_or_else(|| panic!("no source for {}", r.name))
                .clone())
        })
        .await;
        let mut ids = HashMap::new();
        for (i, name) in [WEB, API, IGNORED, MIRROR].into_iter().enumerate() {
            let service = if name == MIRROR { "github" } else { "gitlab" };
            let id: i32 = sourcegull_db::sqlx::query_scalar(
                "INSERT INTO repo (name, external_id, external_service_type, external_service_id) \
                 VALUES ($1, $2, $3, 'https://code.example.com/') RETURNING id",
            )
            .bind(name)
            .bind(i.to_string())
            .bind(service)
            .fetch_one(db.pool())
            .await
            .unwrap();
            node.clone_repo(RepoId(id), name).await;
            ids.insert(name, RepoId(id));
        }

        let config = ConfigHandle::new(1, SiteConfig::default());
        let auth = Authenticator::new(
            db.clone(),
            Arc::new(MemorySessionStore::new()),
            config.clone(),
            PasswordParams::TEST,
        );
        auth.sign_up("admin", "admin@example.com", "correct horse battery")
            .await
            .unwrap();
        let alice = db
            .users()
            .create(&sourcegull_db::NewUser {
                username: "alice".into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .id;
        let actor = auth
            .actor_for(alice, AuthVia::Session)
            .await
            .unwrap()
            .unwrap();
        let (_, token) = auth
            .create_access_token(&actor, alice, &["user:all".into()], "gull", None)
            .await
            .unwrap();

        let recorder = sourcegull_observability::build_recorder().unwrap();
        let state = AppState::new(
            db.clone(),
            config,
            sourcegull_observability::MetricsHandle::from_prometheus(recorder.handle()),
            auth,
        )
        .with_repo_clients(node.clients.clone());
        let router = sourcegull_http_api::finish(
            sourcegull_http_api::public_routes()
                .merge(sourcegull::features::graphql_routes(&state)),
            state,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = CancellationToken::new();
        tokio::spawn(sourcegull_http_api::serve(listener, router, stop.clone()));
        Some(Self {
            _t: t,
            _node: node,
            _sources: sources,
            db,
            port,
            alice,
            token,
            stop,
            ids,
        })
    }

    pub(super) fn env(&self) -> HashMap<String, String> {
        [
            ("SRC_ENDPOINT", format!("http://127.0.0.1:{}", self.port)),
            ("SRC_ACCESS_TOKEN", self.token.clone()),
            ("GREETING", "hi from the environment".to_owned()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
    }
}
