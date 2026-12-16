mod common;

use common::{TestApp, Tool, command_succeeds, example, kernel_path, missing_image, missing_tools};
use mini_paas::build::image_repository;
use mini_paas::db::get_instance_logs;
use mini_paas::lifecycle::delete_app;
use mini_paas::proxy::wait_for_http;
use mini_paas::reaper::reap_idle_deployments;
use mini_paas::runtime::AppRuntime;
use mini_paas::runtime::firecracker::{
    FirecrackerRuntime, find_firecracker_binary, is_kvm_available, sanitize_disk_name,
};
use mini_paas::runtime::network::NetworkPool;
use mini_paas::transmogrifier::transmogrify_docker_image;
use reqwest::{Client, StatusCode, get};
use sqlx::query;
use std::env::set_var;
use std::fs::{read_dir, read_to_string, write};
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::Command;
use std::sync::LazyLock;
use std::time::Duration;
use tempfile::{TempDir, tempdir};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::time::{sleep, timeout};

#[test]
fn test_pure_sanitize_disk_name() {
    assert_eq!(
        sanitize_disk_name("registry.gitlab.com/user/app:v1.0.0"),
        "registry_gitlab_com_user_app_v1_0_0"
    );
    assert_eq!(sanitize_disk_name("simple-app-name"), "simple-app-name");
    assert_eq!(
        sanitize_disk_name("my/nested/image:latest"),
        "my_nested_image_latest"
    );
    assert_eq!(
        sanitize_disk_name("app@sha256:1234567890"),
        "app_sha256_1234567890"
    );
}

#[tokio::test]
async fn test_firecracker_missing_disk_returns_clear_error() {
    let temp = tempdir().unwrap();
    let fc_bin = PathBuf::from("/usr/bin/firecracker");
    let kernel = PathBuf::from("/tmp/vmlinux");
    let disks = temp.path().join("disks");
    let sockets = temp.path().join("sockets");

    let runtime =
        FirecrackerRuntime::with_config(fc_bin, kernel, disks, sockets, NETWORK.clone()).unwrap();

    // If KVM is available, this should fail because the disk file does not exist
    if is_kvm_available() {
        let result = runtime
            .start_app("missing-disk-app", "3000/tcp", 128, vec![])
            .await;
        assert!(result.is_err());
        let err = result.err().unwrap().0;
        assert!(err.contains("Rootfs disk not found") || err.contains("Transmogrify"));
    }
}

#[test]
fn test_firecracker_runtime_directory_creation() {
    let temp = tempdir().unwrap();
    let fc_bin = PathBuf::from("/usr/bin/firecracker");
    let kernel = PathBuf::from("/tmp/vmlinux");
    let disks = temp.path().join("disks");
    let sockets = temp.path().join("sockets");

    let runtime = FirecrackerRuntime::with_config(
        fc_bin,
        kernel,
        disks.clone(),
        sockets.clone(),
        NETWORK.clone(),
    );
    assert!(
        runtime.is_ok(),
        "with_config should succeed and create directories"
    );

    assert!(disks.exists(), "disks directory should be created");
    assert!(sockets.exists(), "sockets directory should be created");
}

#[tokio::test]
async fn test_firecracker_start_fails_gracefully_when_kvm_missing() {
    if is_kvm_available() {
        println!("ℹ️ KVM is available on this host; skipping missing KVM test.");
        return;
    }

    let temp = tempdir().unwrap();
    let fc_bin = PathBuf::from("/usr/bin/firecracker");
    let kernel = PathBuf::from("/tmp/vmlinux");
    let disks = temp.path().join("disks");
    let sockets = temp.path().join("sockets");

    let runtime =
        FirecrackerRuntime::with_config(fc_bin, kernel, disks, sockets, NETWORK.clone()).unwrap();

    let result = runtime.start_app("my-app", "3000/tcp", 128, vec![]).await;
    assert!(
        result.is_err(),
        "start_app must return an error when KVM is not available"
    );

    let err_msg = result.err().unwrap().0;
    assert!(
        err_msg.contains("/dev/kvm") || err_msg.contains("virtualization"),
        "Error message should mention KVM: {}",
        err_msg
    );
}

/// Shared by all tests, as by all apps of a server, so no two microVMs pick the same device.
static NETWORK: LazyLock<NetworkPool> = LazyLock::new(NetworkPool::default);

/// Every test that boots real microVMs lives in this file. Test binaries run one at a time, so
/// they never compete for network devices with another process.
fn missing_microvm_tools() -> bool {
    missing_tools(&[Tool::Docker, Tool::Mkfs, Tool::Kvm, Tool::Firecracker])
}

/// Runtime with its own directories, which are deleted with the returned value.
fn microvm_runtime() -> (TempDir, FirecrackerRuntime) {
    let temp = tempdir().unwrap();
    let runtime = FirecrackerRuntime::with_config(
        find_firecracker_binary().unwrap(),
        kernel_path(),
        temp.path().join("disks"),
        temp.path().join("sockets"),
        NETWORK.clone(),
    )
    .unwrap();
    (temp, runtime)
}

/// Deploying finds its disks through an environment variable, so these tests run one at a time.
static DEPLOYS: Mutex<()> = Mutex::const_new(());

/// Like `microvm_runtime`, for tests that deploy. The caller must hold `DEPLOYS`.
fn deploying_runtime() -> (TempDir, FirecrackerRuntime) {
    let (temp, runtime) = microvm_runtime();
    // SAFETY: the tests that read this variable hold `DEPLOYS`, and Rust guards its own access.
    unsafe { set_var("FIRECRACKER_DISKS_DIR", temp.path().join("disks")) };
    (temp, runtime)
}

async fn create_disk(temp: &TempDir, image: &str) {
    let disk = format!("{}.ext4", sanitize_disk_name(image));
    transmogrify_docker_image(image, &temp.path().join("disks").join(disk))
        .await
        .unwrap();
}

/// Builds an Alpine image whose app serves the output of `script` on every request to port 3000.
fn build_script_image(name: &str, script: &str) -> bool {
    if missing_image("alpine:latest") {
        return false;
    }
    let dir = tempdir().unwrap();
    write(
        dir.path().join("handler"),
        format!("#!/bin/sh\nwhile read -r line && [ ${{#line}} -gt 1 ]; do :; done\nprintf 'HTTP/1.0 200 OK\\r\\n\\r\\n'\n{script}\n"),
    )
    .unwrap();
    write(
        dir.path().join("Dockerfile"),
        "FROM alpine:latest\nWORKDIR /srv/app\nENV FROM_IMAGE='image value' OVERRIDDEN=image\n\
        COPY --chmod=755 handler /handler\n\
        ENTRYPOINT [\"nc\", \"-lk\", \"-p\", \"3000\"]\nCMD [\"-e\", \"/handler\"]\n",
    )
    .unwrap();
    assert!(command_succeeds(
        "docker",
        &["build", "-q", "-t", name, dir.path().to_str().unwrap()]
    ));
    true
}

async fn fetch(address: SocketAddr) -> String {
    wait_for_http(&Client::new(), address, Duration::from_secs(10))
        .await
        .unwrap();
    get(format!("http://{address}"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
}

#[tokio::test]
async fn test_guest_environment() {
    let image = "paas_test_guest_environment";
    if missing_microvm_tools()
        || !build_script_image(
            image,
            r#"echo "pid1=$(cat /proc/1/comm) dir=$PWD"
echo "$FROM_IMAGE|$OVERRIDDEN|$SECRET"
echo "cmdline=$(cat /proc/cmdline)""#,
        )
    {
        return;
    }
    let (temp, runtime) = microvm_runtime();
    create_disk(&temp, image).await;

    let secret = r#"a b  'c' "d" $HOME `id` \ ñ"#;
    let env_vars = vec![format!("SECRET={secret}"), "OVERRIDDEN=user".to_string()];
    let (id, address) = runtime
        .start_app(image, "3000/tcp", 128, env_vars)
        .await
        .unwrap();
    let body = fetch(address).await;
    assert!(body.contains("pid1=nc dir=/srv/app\n"), "{body}");
    assert!(
        body.contains(&format!("image value|user|{secret}\n")),
        "{body}"
    );
    // Readable by every process in the guest, so it must not hold secrets
    let cmdline = body.split("cmdline=").nth(1).unwrap();
    assert!(!cmdline.contains("SECRET"), "{cmdline}");

    // Nothing is left on the host once the microVM is gone
    runtime.stop_app(&id).await.unwrap();
    assert_eq!(runtime.active_vm_count().await, 0);
    assert_eq!(read_dir(temp.path().join("sockets")).unwrap().count(), 0);
}

#[tokio::test]
async fn test_guest_reaches_the_internet_but_not_the_host() {
    let image = "paas_test_guest_network";
    let script = r#"nc -z -w 5 one.one.one.one 80 && echo "internet=yes"
for ip in $(ip route | awk '/default/ {print $3}') $HOST_IP; do
    nc -z -w 2 "$ip" "$HOST_PORT" && echo "host=reachable"
done
echo "done""#;
    if missing_microvm_tools() || !build_script_image(image, script) {
        return;
    }
    let (temp, runtime) = microvm_runtime();
    create_disk(&temp, image).await;

    // Listens on every address, like a database published by Docker
    let service = TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = service.local_addr().unwrap().port();
    // Connecting a UDP socket sends nothing; it only picks this machine's outgoing address
    let probe = UdpSocket::bind("0.0.0.0:0").unwrap();
    probe.connect("1.1.1.1:53").unwrap();
    let host_ip = probe.local_addr().unwrap().ip();
    assert!(TcpStream::connect((host_ip, port)).await.is_ok());

    let env_vars = vec![format!("HOST_IP={host_ip}"), format!("HOST_PORT={port}")];
    let (id, address) = runtime
        .start_app(image, "3000/tcp", 128, env_vars)
        .await
        .unwrap();
    let body = fetch(address).await;
    runtime.stop_app(&id).await.unwrap();
    assert_eq!(body, "internet=yes\ndone\n");
}

#[tokio::test]
async fn test_microvms_run_side_by_side_but_cannot_reach_each_other() {
    let image = "paas_test_guest_neighbours";
    let script = r#"[ -n "$NEIGHBOUR" ] && nc -z -w 2 "$NEIGHBOUR" 3000 && echo "neighbour=reachable"
echo "I am $NAME""#;
    if missing_microvm_tools() || !build_script_image(image, script) {
        return;
    }
    let (temp, runtime) = microvm_runtime();
    create_disk(&temp, image).await;

    let first_env = vec!["NAME=first".to_string()];
    let (first, first_address) = runtime
        .start_app(image, "3000/tcp", 128, first_env)
        .await
        .unwrap();
    assert!(fetch(first_address).await.ends_with("I am first\n"));

    // A second disk: two guests must not write to the same filesystem
    let copy = "paas_test_guest_neighbours_copy";
    assert!(command_succeeds("docker", &["tag", image, copy]));
    create_disk(&temp, copy).await;
    let second_env = vec![
        "NAME=second".to_string(),
        format!("NEIGHBOUR={}", first_address.ip()),
    ];
    let (second, second_address) = runtime
        .start_app(copy, "3000/tcp", 128, second_env)
        .await
        .unwrap();
    assert_ne!(first_address, second_address);
    assert_eq!(fetch(second_address).await, "I am second\n");

    runtime.stop_app(&first).await.unwrap();
    runtime.stop_app(&second).await.unwrap();
}

#[tokio::test]
async fn test_microvm_shuts_down_when_its_app_exits() {
    // Its start command is a shell, which exits right away without input
    let image = "alpine:latest";
    if missing_microvm_tools() || missing_image(image) {
        return;
    }
    let (temp, runtime) = microvm_runtime();
    create_disk(&temp, image).await;
    let (id, _) = runtime
        .start_app(image, "3000/tcp", 128, vec![])
        .await
        .unwrap();
    let shutdown = async {
        while runtime.is_alive(&id).await {
            sleep(Duration::from_millis(50)).await;
        }
    };
    timeout(Duration::from_secs(5), shutdown)
        .await
        .expect("the microVM kept running after its app exited");
}

/// Builds an upload from one of the apps in `examples/`.
fn example_files(name: &str) -> Vec<(String, String)> {
    read_dir(example(name))
        .unwrap()
        .flatten()
        .map(|file| {
            let name = file.file_name().into_string().unwrap();
            (name, read_to_string(file.path()).unwrap())
        })
        .collect()
}

fn docker_output(args: &[&str]) -> String {
    let output = Command::new("docker").args(args).output().unwrap();
    assert!(output.status.success(), "docker {args:?} failed");
    String::from_utf8(output.stdout).unwrap()
}

/// The whole path for every example: deploy through the API, cold start through the proxy, sleep,
/// wake up, deploy again, and delete.
#[tokio::test]
async fn test_examples_run_in_microvms_and_leave_nothing_behind() {
    if missing_microvm_tools() || missing_tools(&[Tool::Nixpacks]) {
        return;
    }
    let _turn = DEPLOYS.lock().await;
    let (temp, runtime) = deploying_runtime();
    let Some(app) = TestApp::start(runtime).await else {
        return;
    };
    let disks = temp.path().join("disks");

    let user = app.create_user(false).await;

    for (name, greeting, log) in [
        ("node", "Hello from Node.js!", "Server running at port 3000"),
        (
            "python",
            "Hello from Python!",
            "Server running at port 3000",
        ),
        ("static", "Hello from a static site!", "GET / HTTP"),
    ] {
        let host = format!("{name}.localhost");
        let mut files = example_files(name);
        let deploy = async |files: &[(String, String)]| {
            let files: Vec<_> = files
                .iter()
                .map(|(n, c)| (n.as_str(), c.as_str()))
                .collect();
            let deployed = app.deploy(&user, &host, &files).await;
            assert_eq!(deployed.status(), StatusCode::OK, "{name}");
        };
        deploy(&files).await;

        for round in ["cold start", "after sleeping"] {
            let response = app.visit(&host).await;
            let status = response.status();
            let body = response.text().await.unwrap();
            assert_eq!(status, StatusCode::OK, "{name}, {round}: {body}");
            assert!(body.contains(greeting), "{name}, {round}: {body}");
            assert_eq!(app.runtime.active_vm_count().await, 1);

            sleep(Duration::from_millis(200)).await; // let the proxy record the visit
            query("UPDATE deployments SET last_accessed_at = NOW() - INTERVAL '10 minutes'")
                .execute(&app.db.pool)
                .await
                .unwrap();
            assert_eq!(reap_idle_deployments(&app.state, 5).await.unwrap(), 1);
            assert_eq!(app.runtime.active_vm_count().await, 0);
        }
        let deployment = app.deployment(&host).await.unwrap();
        let logs = get_instance_logs(&app.db.pool, &deployment.id).await;
        let logs = logs.unwrap().unwrap().content;
        assert!(logs.contains(log), "{name}: {logs}");
        assert!(!logs.contains("SELinux"), "kernel messages: {logs}");

        // The second version replaces the image of the first
        files.push(("version.txt".to_string(), "2".to_string()));
        deploy(&files).await;
        let image = image_repository(&deployment.id);
        let filter = format!("label=mini-paas.app={image}");
        let images = || docker_output(&["images", "--all", "--quiet", "--filter", &filter]);
        assert_eq!(images().lines().count(), 1, "{name}");

        assert_eq!(app.visit(&host).await.status(), StatusCode::OK);
        delete_app(&app.state, &deployment.id).await.unwrap();
        assert_eq!(app.runtime.active_vm_count().await, 0);
        assert_eq!(images(), "", "{name}");
        assert_eq!(read_dir(&disks).unwrap().count(), 0, "{name}");
        let cache = format!("description~={image}");
        let cache = docker_output(&["builder", "du", "--verbose", "--filter", &cache]);
        assert!(!cache.contains("cached mount"), "{name}: {cache}");
    }
}

/// Sends back what it receives over an upgraded connection, and its version and memory otherwise.
const NODE_SERVER: &str = r#"
const server = require("http").createServer((request, response) =>
    response.end(`VERSION ${Math.round(require("os").totalmem() / 1048576)}`));
server.on("upgrade", (request, socket) => {
    socket.write("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n");
    socket.pipe(socket);
});
server.listen(process.env.PORT);
"#;

/// A failed version next to the running one, WebSockets, and more memory.
#[tokio::test]
async fn test_running_microvm_survives_a_failed_deploy() {
    if missing_microvm_tools() || missing_tools(&[Tool::Nixpacks]) {
        return;
    }
    let _turn = DEPLOYS.lock().await;
    let (temp, runtime) = deploying_runtime();
    let Some(app) = TestApp::start(runtime).await else {
        return;
    };
    let user = app.create_user(false).await;
    let host = "live.localhost";
    let deploy = async |source: &str| {
        let files = [
            ("package.json", r#"{"scripts":{"start":"node index.js"}}"#),
            ("index.js", source),
        ];
        let deployed = app.deploy(&user, host, &files).await;
        (deployed.status(), deployed.text().await.unwrap())
    };
    let (status, message) = deploy(&NODE_SERVER.replace("VERSION", "v1")).await;
    assert_eq!(status, StatusCode::OK, "{message}");
    let deployment = app.deployment(host).await.unwrap();

    let mut socket = TcpStream::connect(app.addr).await.unwrap();
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n"
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut received = [0; 1024];
    let length = socket.read(&mut received).await.unwrap();
    assert!(received[..length].starts_with(b"HTTP/1.1 101 "));

    let (status, message) = deploy("throw new Error('bad release')").await;
    assert!(!status.is_success());
    assert!(message.contains("Error: bad release"), "{message}");
    assert!(!message.contains("Kernel panic"), "{message}");
    assert_eq!(app.runtime.active_vm_count().await, 1);
    assert_eq!(read_dir(temp.path().join("disks")).unwrap().count(), 1);

    // The connection opened before that still works
    socket.write_all(b"ping").await.unwrap();
    let length = socket.read(&mut received).await.unwrap();
    assert_eq!(&received[..length], b"ping");

    // Changing the memory stops the app, which closes the connection
    let memory = async || {
        let body = app.visit(host).await.text().await.unwrap();
        let memory = body.strip_prefix("v1 ").expect(&body);
        memory.parse::<u32>().unwrap()
    };
    let before = memory().await;
    let path = format!("/panel/deployments/{}/settings", deployment.id);
    app.submit(&user, &path, "memory_mb=512").await;
    let closed = timeout(Duration::from_secs(5), socket.read(&mut received)).await;
    assert!(matches!(closed, Ok(Ok(0) | Err(_))), "{closed:?}");
    let after = memory().await;
    assert!(before <= 128 && after > 400, "{before} MB, then {after} MB");

    let (status, message) = deploy(&NODE_SERVER.replace("VERSION", "v2")).await;
    assert_eq!(status, StatusCode::OK, "{message}");
    let body = app.visit(host).await.text().await.unwrap();
    assert!(body.starts_with("v2 "), "{body}");
    assert_eq!(app.runtime.active_vm_count().await, 1);
    delete_app(&app.state, &deployment.id).await.unwrap();
    assert_eq!(app.runtime.active_vm_count().await, 0);
}
