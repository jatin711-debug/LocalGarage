//! The `lg` program as people run it.

use std::io::Write as _;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const PASSWORD: &str = "a-long-password-123";

fn lg(args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_lg"))
        .args(args)
        .env_remove("LG_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    let stdin = stdin.to_vec();
    // It may stop reading early, and its output must not fill up meanwhile.
    let writer = std::thread::spawn(move || {
        let _ = pipe.write_all(&stdin);
    });
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap();
    output
}

fn init(vault: &Path, password: &str) -> Output {
    let vault = vault.to_str().unwrap();
    let args = [
        "init",
        vault,
        "--admin-username",
        "ana",
        "--admin-password-stdin",
    ];
    lg(&args, password.as_bytes())
}

struct Node {
    process: Child,
    url: String,
}

impl Node {
    fn start(vault: &Path) -> Node {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = free.local_addr().unwrap();
        drop(free);
        let process = Command::new(env!("CARGO_BIN_EXE_lg"))
            .args([
                "serve",
                vault.to_str().unwrap(),
                "--allow-anonymous",
                "--bind",
            ])
            .arg(address.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let node = Node {
            process,
            url: format!("http://{address}"),
        };
        let began = Instant::now();
        while std::net::TcpStream::connect(address).is_err() {
            assert!(
                began.elapsed() < Duration::from_secs(30),
                "it does not start"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        node
    }

    fn put(&self, name: &str, file: &str, stdin: &[u8]) {
        let output = lg(&["put", &self.url, name, file], stdin);
        assert!(output.status.success(), "{output:?}");
    }

    fn get(&self, name: &str, dir: &Path) -> Vec<u8> {
        let out = dir.join("got");
        let _ = std::fs::remove_file(&out);
        let output = lg(&["get", &self.url, name, out.to_str().unwrap()], b"");
        assert!(output.status.success(), "{output:?}");
        std::fs::read(out).unwrap()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
fn a_refused_init_leaves_nothing_behind() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    assert!(!init(&vault, "short").status.success());
    assert!(!vault.exists());
    // So that it works once the password is long enough.
    assert!(init(&vault, PASSWORD).status.success());
}

/// A pipe says that it is zero bytes long, and that is what was stored.
#[test]
fn what_comes_through_a_pipe_is_stored_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    assert!(init(&vault, PASSWORD).status.success());
    let node = Node::start(&vault);

    let chunk = 4 * 1024 * 1024;
    for size in [0, 10, chunk - 1, chunk, 3 * chunk + 17] {
        let data: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
        node.put("piped", "-", &data);
        assert!(node.get("piped", tmp.path()) == data, "{size} bytes");
    }
    #[cfg(unix)]
    {
        node.put("device", "/dev/stdin", b"through the device");
        assert_eq!(node.get("device", tmp.path()), b"through the device");
    }
    let file = tmp.path().join("file");
    std::fs::write(&file, b"an ordinary file").unwrap();
    node.put("file", file.to_str().unwrap(), b"");
    assert_eq!(node.get("file", tmp.path()), b"an ordinary file");
}

/// `systemctl stop` sends SIGTERM.
#[cfg(unix)]
#[test]
fn a_node_told_to_stop_closes_its_vault() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    assert!(init(&vault, PASSWORD).status.success());
    let mut node = Node::start(&vault);
    node.put("file", "-", b"content");
    let stop = Command::new("kill")
        .arg(node.process.id().to_string())
        .status();
    assert!(stop.unwrap().success());
    let began = Instant::now();
    assert!(node.process.wait().unwrap().success());
    assert!(began.elapsed() < Duration::from_secs(20));

    let status = lg(&["status", vault.to_str().unwrap()], b"");
    let text = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(text.contains("Previous shutdown:   Clean"), "{text}");
}

#[test]
fn a_service_definition_survives_an_awkward_path() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("50% off & $HOME <b> it's");
    let vault = vault.to_str().unwrap();
    let generate = |target: &str| {
        let args = ["service", "generate", vault, "--target", target, "--tls"];
        let output = lg(&args, b"");
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };

    let unit = generate("systemd");
    let escaped = vault.replace('\\', r"\\").replace('%', "%%");
    let exec = unit.lines().find(|line| line.starts_with("ExecStart="));
    let in_exec = escaped.replace('$', "$$");
    assert!(
        exec.unwrap().ends_with(&format!(
            r#"lg" "serve" "{in_exec}" "--bind" "127.0.0.1:7700" "--tls""#
        )) || !cfg!(target_os = "linux")
    );
    assert!(unit.contains(&format!("ReadWritePaths=\"{escaped}\"\n")));
    assert!(unit.contains("\nUser=localgarage\n"), "not as root");

    let plist = generate("launchd");
    assert!(plist.starts_with("<?xml"), "nothing may come before this");
    let escaped = vault.replace('&', "&amp;").replace('<', "&lt;");
    assert!(plist.contains(&format!("<string>{escaped}</string>")));

    let task = generate("windows");
    let escaped = vault.replace('\'', "''");
    assert!(task.contains(&format!(
        "-Argument 'serve \"{escaped}\" --bind 127.0.0.1:7700 --tls'"
    )));
}

/// Anybody on the way could read it, and then run the node.
#[test]
fn an_administrators_password_is_not_sent_in_the_clear() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    assert!(init(&vault, PASSWORD).status.success());
    let list = |url: &str| {
        let sign_in = ["--admin-username", "ana", "--admin-password-stdin"];
        let args = [&["token", "list", url][..], &sign_in].concat();
        lg(&args, PASSWORD.as_bytes())
    };

    // An address for documentation, where nothing ever answers.
    let refused = list("http://192.0.2.1:7700");
    let why = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success());
    assert!(why.contains("without encryption"), "{why}");

    // This machine is not a network.
    let node = Node::start(&vault);
    let listed = list(&node.url);
    let why = String::from_utf8_lossy(&listed.stderr);
    assert!(listed.status.success(), "{why}");
}
