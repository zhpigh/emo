use std::time::Duration;

use emo_core::EmoError;
use emo_daemon::ipc::WECHAT_DETECTION_ONLY;
use emo_daemon::{
    Command, EmoPaths, ExclusiveFileLock, IpcClient, Request, Response, ResponseBody, ServerConfig,
    ensure_running, start,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

#[tokio::test]
async fn previous_success_does_not_authorize_an_old_or_unknown_daemon_on_the_same_home() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path());
    let daemon = start(paths.clone(), ServerConfig::default(), Vec::new())
        .await
        .unwrap();
    let client = ensure_running(&paths).await.unwrap();
    assert!(matches!(
        client.request(Command::ListChannels).await.unwrap(),
        ResponseBody::Channels { .. }
    ));
    daemon.shutdown().await.unwrap();

    let _lock = ExclusiveFileLock::try_acquire(&paths.lock()).unwrap();
    std::fs::write(paths.token(), "synthetic-token").unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    // An ordinary Pong with the same package version is insufficient. So is
    // an unfamiliar contract, even if the rest of the handshake matches.
    for (command, contract) in [
        (Command::ListConversations, None),
        (
            Command::DesktopStatus {
                connector: "wechat".into(),
            },
            Some("unknown_desktop_contract"),
        ),
        (
            Command::ConfirmLineSend {
                operation_id: "fixture".into(),
                owner_confirmation: "fixture".into(),
            },
            None,
        ),
    ] {
        let attempt = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut peer = BufReader::new(stream).lines();
            let probe = receive(&mut peer).await;
            assert!(matches!(probe.command, Command::Ping));
            respond(
                &mut peer,
                Response::new(
                    probe.id,
                    ResponseBody::Pong {
                        version: env!("CARGO_PKG_VERSION").into(),
                        desktop_contract: contract.map(str::to_owned),
                    },
                ),
            )
            .await;
            assert!(
                peer.next_line().await.unwrap().is_none(),
                "operation reached peer"
            );
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(client.request(command), attempt)
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(EmoError::DaemonIncompatible)));
    }
}

#[tokio::test]
async fn legacy_stop_acknowledgement_does_not_prove_that_the_home_lock_is_free() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path());
    paths.prepare().unwrap();
    let mut lock = ExclusiveFileLock::try_acquire(&paths.lock()).unwrap();
    std::fs::write(paths.token(), "synthetic-token").unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    let paths_for_stop = paths.clone();
    let stop = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_emo-daemon"))
            .args(["stop", "--home"])
            .arg(&paths_for_stop.root)
            .output()
            .unwrap()
    });
    let legacy = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut peer = BufReader::new(stream).lines();
        let request = receive(&mut peer).await;
        assert!(matches!(request.command, Command::Stop));
        respond(&mut peer, Response::new(request.id, ResponseBody::Stopping)).await;
    };
    let (output, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(stop, legacy) })
            .await
            .unwrap();
    let output = output.unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("exit not verified"));

    let check_stopped = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_emo-daemon"))
            .args(["check-stopped", "--home"])
            .arg(&paths.root)
            .output()
            .unwrap()
    };
    assert!(
        !check_stopped().status.success(),
        "Stop did not release the lock"
    );
    lock.release();
    assert!(check_stopped().status.success());
    // The lock probe succeeds independently of the socket inode and does not
    // modify it or the token. The operator still has to confirm process exit.
    assert!(paths.socket().exists());
    assert!(paths.token().exists());
}

#[test]
fn verified_start_rejects_an_unknown_contract_before_creating_runtime_files() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("not-created"));
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_emo-daemon"))
        .args(["run", "--home"])
        .arg(&paths.root)
        .args(["--require-desktop-contract", "unknown_desktop_contract"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!paths.root.exists());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unsupported daemon desktop contract")
    );
}

#[tokio::test]
async fn capable_peer_must_receive_the_operation_on_the_probed_stream() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path());
    paths.prepare().unwrap();
    std::fs::write(paths.token(), "synthetic-token").unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    let client = IpcClient::new(&paths);
    let peer = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut peer = BufReader::new(stream).lines();
        let probe = receive(&mut peer).await;
        assert!(matches!(probe.command, Command::Ping));
        respond(
            &mut peer,
            Response::new(
                probe.id,
                ResponseBody::Pong {
                    version: "fixture".into(),
                    desktop_contract: Some(WECHAT_DETECTION_ONLY.into()),
                },
            ),
        )
        .await;
        let operation = receive(&mut peer).await;
        assert!(matches!(operation.command, Command::ListChannels));
        respond(
            &mut peer,
            Response::new(operation.id, ResponseBody::Channels { channels: vec![] }),
        )
        .await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(client.request(Command::ListChannels), peer)
    })
    .await
    .unwrap();
    assert!(matches!(result.unwrap(), ResponseBody::Channels { .. }));
}

async fn receive(peer: &mut tokio::io::Lines<BufReader<UnixStream>>) -> Request {
    serde_json::from_str(&peer.next_line().await.unwrap().unwrap()).unwrap()
}

async fn respond(peer: &mut tokio::io::Lines<BufReader<UnixStream>>, response: Response) {
    peer.get_mut()
        .write_all(&emo_daemon::client::encode_line(&response).unwrap())
        .await
        .unwrap();
}
