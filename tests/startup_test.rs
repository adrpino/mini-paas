//! Starts the real server binary with different settings.
mod common;

use common::TestDb;
use std::{net::UdpSocket, process::Stdio};
use tempfile::{TempDir, tempdir};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    net::TcpStream,
    process::{Child, Command},
};

const PRIVATE_KEY: (&str, &str) = ("PAAS_MASTER_KEY", "a-private-key-of-exactly-32-byte");
const PUBLIC_HOST: (&str, &str) = ("PAAS_HOST", "0.0.0.0");

fn spawn_server(dir: &TempDir, db: &TestDb, settings: &[(&str, &str)]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_mini-paas"))
        .current_dir(dir.path()) // away from the developer's .env
        .env_remove("PAAS_HOST")
        .env_remove("PAAS_MASTER_KEY")
        .env_remove("ADMIN_EMAIL")
        .env_remove("ADMIN_PASSWORD")
        .envs([("PAAS_RUNTIME", "mock"), ("PAAS_PORT", "0")])
        .env("DATABASE_URL", db.url())
        .envs(settings.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// Returns the port once the server listens, or its error output if it exits instead.
async fn start(server: &mut Child) -> Result<u16, String> {
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    while let Some(line) = lines.next_line().await.unwrap() {
        if line.contains("Listening") {
            return Ok(line.rsplit(':').next().unwrap().parse().unwrap());
        }
    }
    let mut error = String::new();
    let stderr = server.stderr.as_mut().unwrap();
    stderr.read_to_string(&mut error).await.unwrap();
    assert!(!server.wait().await.unwrap().success());
    Err(error)
}

#[tokio::test]
async fn test_public_access_requires_private_credentials() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let dir = tempdir().unwrap();

    // Connecting a UDP socket sends nothing; it only picks this machine's network address
    let probe = UdpSocket::bind("0.0.0.0:0").unwrap();
    probe.connect("1.1.1.1:53").unwrap();
    let network_ip = probe.local_addr().unwrap().ip();

    // The defaults work, but only from this computer
    let mut local = spawn_server(&dir, &db, &[]);
    let port = start(&mut local).await.unwrap();
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_ok());
    assert!(TcpStream::connect((network_ip, port)).await.is_err());
    local.kill().await.unwrap();

    let mut default_key = spawn_server(&dir, &db, &[PUBLIC_HOST]);
    let error = start(&mut default_key).await.unwrap_err();
    assert!(error.contains("PAAS_MASTER_KEY"), "{error}");

    // A new admin does not replace the default one that the first start created
    let new_admin = [
        PUBLIC_HOST,
        PRIVATE_KEY,
        ("ADMIN_EMAIL", "me@example.com"),
        ("ADMIN_PASSWORD", "private"),
    ];
    let mut old_admin_left = spawn_server(&dir, &db, &new_admin);
    let error = start(&mut old_admin_left).await.unwrap_err();
    assert!(error.contains("admin@example.com"), "{error}");

    let private = [PUBLIC_HOST, PRIVATE_KEY, ("ADMIN_PASSWORD", "private")];
    let mut public = spawn_server(&dir, &db, &private);
    let port = start(&mut public).await.unwrap();
    assert!(TcpStream::connect((network_ip, port)).await.is_ok());
}
