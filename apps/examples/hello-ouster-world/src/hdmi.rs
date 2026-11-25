//! Render demand while the HDMI mirror is connected.

use std::io::ErrorKind;

use anyhow::Context;
use tokio::io::AsyncReadExt;
use tokio::net::UnixListener;

use crate::display::{runtime_dir, DisplayState};

const SOCKET_NAME: &str = "hdmi.sock";

pub fn serve(display: DisplayState) -> anyhow::Result<()> {
    let path = runtime_dir().join(SOCKET_NAME);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(error) => {
                    tracing::warn!(%error, "HDMI demand listener stopped");
                    break;
                }
            };
            display.set_hdmi_consumer(true);
            let _ = socket.read_u8().await;
            display.set_hdmi_consumer(false);
        }
    });
    Ok(())
}
