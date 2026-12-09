//! `Node` against a fake Pathfinder: this test binary runs itself as the node
//! when `FAKE_NODE` is set.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::Duration;

use benchmark_harness::node::{Node, StarknetNetwork};
use rustix::process::{test_kill_process, Pid};

type Test = fn(&Path);

fn main() {
    if let Ok(mode) = std::env::var("FAKE_NODE") {
        return fake_node(&mode);
    }
    let tests: [(&str, Test); 4] = [
        ("starts_and_stops", starts_and_stops),
        ("fails_when_the_node_exits", fails_when_the_node_exits),
        (
            "kills_a_node_ignoring_sigterm",
            kills_a_node_ignoring_sigterm,
        ),
        ("refuses_a_busy_port", refuses_a_busy_port),
    ];
    for (name, test) in tests {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("source.sqlite"), [0; 10]).unwrap();
        test(dir.path());
        println!("test {name} ... ok");
    }
}

fn starts_and_stops(dir: &Path) {
    let mut node = start(dir, "ok", free_port()).unwrap();
    node.wait_until_ready().unwrap();
    node.stop(Duration::from_secs(5)).unwrap();
    // The fake writes a 5 byte WAL.
    assert_eq!(node.db_size(), 15);
    assert_cleaned_up(node);
}

fn fails_when_the_node_exits(dir: &Path) {
    let mut node = start(dir, "exit", free_port()).unwrap();
    let err = node.wait_until_ready().unwrap_err();
    assert!(err.to_string().contains("exited"), "{err}");
    assert_cleaned_up(node);
}

fn kills_a_node_ignoring_sigterm(dir: &Path) {
    let mut node = start(dir, "ignore-term", free_port()).unwrap();
    node.wait_until_ready().unwrap();
    let err = node.stop(Duration::from_millis(500)).unwrap_err();
    assert!(err.to_string().contains("killed"), "{err}");
    assert_cleaned_up(node);
}

fn refuses_a_busy_port(dir: &Path) {
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let err = start(dir, "ok", busy.local_addr().unwrap()).err().unwrap();
    assert!(err.to_string().contains("in use"), "{err}");
    assert!(!data_dir(dir).exists());
}

fn start(dir: &Path, mode: &str, monitor: SocketAddr) -> anyhow::Result<Node> {
    // The child inherits it.
    std::env::set_var("FAKE_NODE", mode);
    Node::start(
        &std::env::current_exe().unwrap(),
        &dir.join("source.sqlite"),
        data_dir(dir),
        StarknetNetwork::Mainnet,
        "ws://unused",
        monitor,
        &dir.join("node.log"),
    )
}

fn data_dir(dir: &Path) -> PathBuf {
    dir.join("node")
}

fn free_port() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

/// No process and no copy of the database are left once the node is dropped.
fn assert_cleaned_up(node: Node) {
    let pid = Pid::from_raw(node.pid() as i32).unwrap();
    let data_dir = node.data_dir().to_path_buf();
    drop(node);
    assert!(
        test_kill_process(pid).is_err(),
        "process {pid:?} still runs"
    );
    assert!(!data_dir.exists(), "{} still exists", data_dir.display());
}

/// Writes a WAL, then answers every request on the monitor address with 200.
fn fake_node(mode: &str) {
    match mode {
        "exit" => std::process::exit(1),
        // SAFETY: nothing else runs yet.
        "ignore-term" => unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        },
        _ => {}
    }
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| {
        let i = args.iter().position(|arg| arg == name).unwrap();
        args[i + 1].clone()
    };
    let data_dir = PathBuf::from(arg("--data-directory"));
    std::fs::write(data_dir.join("mainnet.sqlite-wal"), [0; 5]).unwrap();

    // Like a migration.
    std::thread::sleep(Duration::from_millis(200));
    let listener = TcpListener::bind(arg("--monitor-address")).unwrap();
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        let _ = stream.read(&mut [0; 1024]);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
    }
}
