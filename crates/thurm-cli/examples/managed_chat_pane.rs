//! Headless fixture for scripts/test-managed-chat.py.
use thurm_client::{Client, ConnectOptions};
use thurm_proto::{CreatePane, Request, Response};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::args().nth(1).ok_or("missing fixture root")?;
    let client = Client::connect(
        ConnectOptions {
            socket: std::path::Path::new(&root).join("sock"),
            client_name: "managed-chat-smoke",
            ..Default::default()
        },
        |_| {},
        || {},
    )?;
    let Response::PaneCreated { pane } = client.request(Request::CreatePane(CreatePane {
        cwd: Some(root),
        command: Some(vec!["/bin/sh".into()]),
        ..Default::default()
    }))?
    else {
        return Err("expected PaneCreated".into());
    };
    println!("{pane}");
    Ok(())
}
