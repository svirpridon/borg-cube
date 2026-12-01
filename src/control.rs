//! The control socket (PLAN.md "Protocol"): one JSON request per
//! connection, one JSON reply; `EventStream` then streams events.

use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast::error::RecvError;
use tracing::warn;

use crate::daemon::Daemon;
use crate::ipc::{Event, Reply, Request, Response};

const MAX_REQUEST: u64 = 1 << 20;

pub async fn serve(d: Arc<Daemon>, listener: UnixListener) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(connection(d.clone(), stream));
            }
            Err(e) => {
                warn!("control socket: accept: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
}

async fn write_line<T: serde::Serialize>(
    w: &mut (impl AsyncWriteExt + Unpin),
    v: &T,
) -> std::io::Result<()> {
    let mut s = serde_json::to_string(v).expect("serializable");
    s.push('\n');
    w.write_all(s.as_bytes()).await?;
    w.flush().await
}

async fn connection(d: Arc<Daemon>, stream: UnixStream) {
    let (rd, mut wr) = stream.into_split();
    let mut line = String::new();
    if BufReader::new(rd.take(MAX_REQUEST))
        .read_line(&mut line)
        .await
        .is_err()
    {
        return;
    }
    let req = match parse(line.trim()) {
        Ok(r) => r,
        Err(e) => {
            let reply: Reply = Err(e);
            let _ = write_line(&mut wr, &reply).await;
            return;
        }
    };
    if req == Request::EventStream {
        // Subscribe before taking the snapshot, so nothing falls in between.
        let mut rx = d.subscribe();
        let ok: Reply = Ok(Response::Handled);
        if write_line(&mut wr, &ok).await.is_err()
            || write_line(&mut wr, &Event::State(d.status()))
                .await
                .is_err()
        {
            return;
        }
        loop {
            let ev = match rx.recv().await {
                Ok(ev) => ev,
                Err(RecvError::Lagged(_)) => Event::State(d.status()),
                Err(RecvError::Closed) => return,
            };
            if write_line(&mut wr, &ev).await.is_err() {
                return;
            }
        }
    }
    let reply = d.handle(req).await;
    let _ = write_line(&mut wr, &reply).await;
}

fn parse(line: &str) -> Result<Request, String> {
    serde_json::from_str(line).map_err(|e| format!("bad request: {e}"))
}
