//! Headless fixture for scripts/test-managed-chat.py.
use thurm_client::{Client, ConnectOptions};
use thurm_proto::{CreatePane, Request, Response};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::args().nth(1).ok_or("missing fixture root")?;
    let client = Client::connect_with(
        ConnectOptions {
            socket: std::path::Path::new(&root).join("sock"),
            client_name: "managed-chat-smoke",
            ..Default::default()
        },
        &[thurm_proto::CAP_MOBILE],
        |_| {},
        || {},
    )?;
    // Advertising mobile capabilities alone must not authorize this fixture.
    // The subsequent requests come from the trusted CLI binary.
    assert!(!client.has_capability("managed-chat-v2"));
    let Response::PaneCreated { pane } = client.request(Request::CreatePane(CreatePane {
        cwd: Some(
            std::path::Path::new(&root)
                .join("project")
                .to_string_lossy()
                .into_owned(),
        ),
        command: Some(vec!["/bin/sh".into()]),
        ..Default::default()
    }))?
    else {
        return Err("expected PaneCreated".into());
    };
    println!("{pane}");
    Ok(())
}
