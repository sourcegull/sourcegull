//! Exercise the command as a shell caller, including stdout, stderr and exit status.

use std::process::{Output, Stdio};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

use super::server::{Server, WEB};

fn gull() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gull"));
    cmd.arg("search")
        .env_remove("SOURCEGULL_ENDPOINT")
        .env_remove("SOURCEGULL_ACCESS_TOKEN")
        .env_remove("SRC_ACCESS_TOKEN")
        .kill_on_drop(true);
    cmd
}

async fn search(server: &Server, args: &[&str]) -> Output {
    gull().envs(server.env()).args(args).output().await.unwrap()
}

#[tokio::test]
async fn search_cli_against_instance() {
    let Some(server) = Server::start().await else {
        return;
    };
    let query = format!("repo:^{WEB}$ type:file package main");
    let text = search(&server, &[&query]).await;
    assert!(text.status.success(), "{text:?}");
    assert_eq!(
        String::from_utf8_lossy(&text.stdout),
        format!("{WEB}/src/main.go:1: package main\n")
    );

    let json = search(&server, &["--jsonl", &query]).await;
    assert!(json.status.success(), "{json:?}");
    let row: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(row["repository"], WEB);
    assert_eq!(row["lineMatches"][0]["lineNumber"], 0);
    assert!(row["commit"].is_string());

    let empty = search(&server, &["type:file absentneedle"]).await;
    assert!(
        empty.status.success() && empty.stdout.is_empty(),
        "{empty:?}"
    );

    let limited = search(&server, &["type:repo count:1", "--jsonl"]).await;
    assert!(!limited.status.success());
    assert!(String::from_utf8_lossy(&limited.stderr).contains("display limit"));
    serde_json::from_slice::<serde_json::Value>(&limited.stdout).unwrap();

    let exact = search(&server, &[&format!("type:repo repo:^{WEB}$ count:1")]).await;
    assert!(exact.status.success(), "{exact:?}");

    let unauthenticated = gull()
        .envs(server.env())
        .env_remove("SRC_ACCESS_TOKEN")
        .arg(&query)
        .output()
        .await
        .unwrap();
    assert!(!unauthenticated.status.success());
    assert!(String::from_utf8_lossy(&unauthenticated.stderr).contains("401"));

    let invalid = search(&server, &["count:invalid"]).await;
    assert!(
        !invalid.status.success() && invalid.stdout.is_empty(),
        "{invalid:?}"
    );
}

/// The peer waits for the caller to see its first match, then drops the stream.
#[tokio::test]
async fn streams_before_completion_and_fails_on_disconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut child = gull()
        .env(
            "SRC_ENDPOINT",
            format!("http://{}", listener.local_addr().unwrap()),
        )
        .arg("type:repo")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = BufReader::new(&mut socket).lines();
        while let Some(line) = request.next_line().await.unwrap() {
            if line.is_empty() {
                break;
            }
        }
        let response = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n",
            ": keepalive\r\n\r\nevent: matches\r\n",
            "data: [{\"type\":\"repo\",\"repository\":\"host/one\"}]\r\n\r\n"
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(
            stdout.next_line().await.unwrap().as_deref(),
            Some("host/one")
        );
        drop(socket);
        let output = child.wait_with_output().await.unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("before the done event"));
    })
    .await
    .expect("first match must be visible while the stream is open");
}
