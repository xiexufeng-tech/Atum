use super::super::SubscriptionEvent;
use super::*;
use crate::api::schema::SuccessResponse;
use interprocess::local_socket::traits::Listener as _;
use std::io::{BufRead, BufReader, Write};

fn wire_snapshot(revision: u64, binding: &str) -> ResponseResult {
    ResponseResult::ChatSnapshot {
        chat: Some(Chat {
            provider: Provider::Codex,
            binding: binding.into(),
            messages: vec![],
            control: None,
            thinking: false,
            supports_image_input: true,
            supports_file_input: true,
            question: None,
        }),
        session_id: Some("native-id".into()),
        agent_status: AgentStatus::Idle,
        revision,
    }
}

#[test]
fn subscription_recovers_gaps_and_rejects_replaced_conversation() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("sdk.sock");
    let listener = crate::ipc::bind_private_local_listener(&socket).unwrap();
    let worker = std::thread::spawn(move || {
        for (revision, binding) in [(3, "a"), (3, "a"), (7, "a"), (8, "a"), (0, "b")] {
            let mut stream = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&mut stream).read_line(&mut request).unwrap();
            let request: Request = serde_json::from_str(&request).unwrap();
            assert!(matches!(request.method, Method::ChatSnapshot(_)));
            let response = SuccessResponse {
                id: request.id,
                result: wire_snapshot(revision, binding),
            };
            writeln!(stream, "{}", serde_json::to_string(&response).unwrap()).unwrap();
        }
    });
    let handle = AgentSession::bind(
        ApiClient::for_target(ConnectionTarget::SocketPath(socket)),
        SessionInfo {
            id: SessionId::Pane("pane-1".into()),
            pane_id: "pane-1".into(),
            provider: Provider::Codex,
            workspace_id: None,
            workspace_label: None,
            tab_id: None,
            tab_label: None,
            cwd: None,
            title: None,
            binding: None,
            native_session_id: None,
        },
    )
    .unwrap();
    let mut events = handle.subscribe().unwrap();
    assert!(
        matches!(events.poll().unwrap(), Some(SubscriptionEvent::Initial(s)) if s.revision == 3)
    );
    assert_eq!(
        events.poll().unwrap(),
        Some(SubscriptionEvent::Gap {
            previous_revision: 3,
            current_revision: 7
        })
    );
    assert!(
        matches!(events.poll().unwrap(), Some(SubscriptionEvent::Resynced(s)) if s.revision == 7)
    );
    assert!(
        matches!(events.poll().unwrap(), Some(SubscriptionEvent::Updated(s)) if s.revision == 8)
    );
    assert_eq!(events.poll().unwrap_err().code, "stale_binding");
    worker.join().unwrap();
}
