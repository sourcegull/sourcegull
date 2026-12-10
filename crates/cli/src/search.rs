//! Interactive search using the instance's streaming API.

use std::io::{self, Write};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use eventsource_stream::Eventsource;
use futures::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde::Deserialize;
use serde_json::Value;

use crate::env::{Credential, Env, Instance};

/// Arguments for a streaming search.
#[derive(Debug, clap::Args)]
#[command(
    after_help = "Set SOURCEGULL_ENDPOINT to the instance URL and SOURCEGULL_ACCESS_TOKEN for private access.
A complete search exits 0. Partial results or errors are reported on stderr and exit nonzero."
)]
pub struct SearchArgs {
    /// Search query, including any filters. Quote the query as one argument.
    pub query: String,
    /// Write one JSON object per match to stdout.
    #[arg(long)]
    pub jsonl: bool,
}

/// Streams one search until the final event, reporting partial results on stderr.
pub async fn run(args: &SearchArgs, env: &dyn Env) -> anyhow::Result<()> {
    let instance = Instance::from_env(env)?;
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .user_agent(concat!("gull/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let mut request = http
        .get(instance.url("/.api/search/stream"))
        .query(&[("q", &args.query)])
        .header(ACCEPT, "text/event-stream");
    // GitLab's CI job token is scoped to SCIP uploads.
    if let Credential::AccessToken(token) = &instance.credential {
        request = request.header(AUTHORIZATION, format!("token {token}"));
    }
    let response = request.send().await?.error_for_status()?;
    let mime = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .unwrap_or_default();
    ensure!(
        mime.trim().eq_ignore_ascii_case("text/event-stream"),
        "expected a search event stream, received {mime:?}"
    );
    let mut events = response.bytes_stream().eventsource();
    let mut received_final_progress = false;
    let mut partial = false;
    while let Some(event) = events.next().await {
        let event = event.context("reading the search stream")?;
        match event.event.as_str() {
            "matches" => {
                let rows: Vec<Value> =
                    serde_json::from_str(&event.data).context("invalid matches event")?;
                let mut out = io::stdout().lock();
                for row in rows {
                    if args.jsonl {
                        writeln!(out, "{row}")?;
                    } else {
                        TextMatch::deserialize(&row)?.write(&mut out)?;
                    }
                }
                out.flush()?;
            }
            "progress" => {
                let progress: Progress = serde_json::from_str(&event.data)?;
                if progress.done {
                    received_final_progress = true;
                    for skip in progress.skipped {
                        eprintln!("{}: {}", skip.title, skip.message);
                        // Forks and archives can be outside the query's default scope.
                        partial |=
                            !matches!(skip.reason.as_str(), "repository-fork" | "excluded-archive");
                    }
                }
            }
            "alert" => {
                let alert: Alert = serde_json::from_str(&event.data)?;
                eprintln!("{} {}", alert.title, alert.description);
                partial = true;
            }
            "error" => {
                let error: SearchError = serde_json::from_str(&event.data)?;
                bail!("{}", error.message);
            }
            "done" => {
                ensure!(!partial, "search did not complete in full");
                ensure!(received_final_progress, "missing final search progress");
                return Ok(());
            }
            _ => {}
        }
    }
    bail!("search stream ended before the done event")
}

#[derive(Deserialize)]
struct Progress {
    done: bool,
    skipped: Vec<Skipped>,
}

#[derive(Deserialize)]
struct Skipped {
    reason: String,
    title: String,
    message: String,
}

#[derive(Deserialize)]
struct Alert {
    title: String,
    #[serde(default)]
    description: String,
}

#[derive(Deserialize)]
struct SearchError {
    message: String,
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum TextMatch<'a> {
    Content {
        repository: &'a str,
        path: &'a str,
        #[serde(borrow)]
        line_matches: Vec<Line<'a>>,
    },
    Path {
        repository: &'a str,
        path: &'a str,
    },
    Symbol {
        repository: &'a str,
        path: &'a str,
        #[serde(borrow)]
        symbols: Vec<Symbol<'a>>,
    },
    Commit {
        repository: &'a str,
        oid: &'a str,
        message: &'a str,
    },
    Repo {
        repository: &'a str,
    },
    Person {
        handle: &'a str,
    },
    Team {
        handle: &'a str,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Line<'a> {
    line_number: u32,
    line: &'a str,
}

#[derive(Deserialize)]
struct Symbol<'a> {
    name: &'a str,
    line: u32,
}

impl TextMatch<'_> {
    fn write(self, out: &mut impl Write) -> io::Result<()> {
        match self {
            Self::Content {
                repository,
                path,
                line_matches,
            } => {
                if line_matches.is_empty() {
                    writeln!(out, "{repository}/{path}")?;
                }
                for m in line_matches {
                    writeln!(
                        out,
                        "{repository}/{path}:{}: {}",
                        u64::from(m.line_number) + 1,
                        m.line
                    )?;
                }
            }
            Self::Path { repository, path } => writeln!(out, "{repository}/{path}")?,
            Self::Symbol {
                repository,
                path,
                symbols,
            } => {
                for s in symbols {
                    writeln!(out, "{repository}/{path}:{}: {}", s.line, s.name)?;
                }
            }
            Self::Commit {
                repository,
                oid,
                message,
            } => {
                writeln!(
                    out,
                    "{repository}@{oid} {}",
                    message.lines().next().unwrap_or_default()
                )?;
            }
            Self::Repo { repository } => writeln!(out, "{repository}")?,
            Self::Person { handle } | Self::Team { handle } => writeln!(out, "{handle}")?,
        }
        Ok(())
    }
}
