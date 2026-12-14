use crate::{
    error::{Failure, Result},
    session::Lease,
};
use axum::body::{Body, Bytes};
use codex_client::ByteStream;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::json;
use std::{io, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_stream::wrappers::ReceiverStream;

pub async fn first(bytes: &mut ByteStream) -> Result<Bytes> {
    while let Some(chunk) = bytes.next().await {
        let chunk = chunk.map_err(|_| Failure::protocol())?;
        if !chunk.is_empty() {
            return Ok(chunk);
        }
    }
    Err(Failure::protocol())
}

// ChatGPT may omit Content-Type. Only accept a recognizable SSE prefix, even
// when transport chunks split the field name. Replay every byte downstream.
pub async fn first_untyped_sse(bytes: &mut ByteStream) -> Result<Bytes> {
    const PREFIXES: [&[u8]; 3] = [b"event:", b"data:", b":"];
    let mut chunk = first(bytes).await?;
    while !PREFIXES.iter().any(|prefix| chunk.starts_with(prefix)) {
        if !PREFIXES.iter().any(|prefix| prefix.starts_with(&chunk)) {
            return Err(Failure::protocol());
        }
        let next = first(bytes).await?;
        chunk = Bytes::from([chunk.as_ref(), next.as_ref()].concat());
    }
    Ok(chunk)
}

// Inspect complete SSE data records without re-encoding any bytes sent downstream.
#[derive(Default)]
struct Observer {
    line: Vec<u8>,
    data: Vec<u8>,
    size: usize,
    cr: bool,
}

#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
}

impl Observer {
    fn feed(&mut self, bytes: &[u8], limit: usize) -> io::Result<Option<&'static str>> {
        for &byte in bytes {
            if self.cr && byte == b'\n' {
                self.cr = false;
                continue;
            }
            self.cr = byte == b'\r';
            self.size += 1;
            if self.size > limit {
                return Err(io::Error::other("event too large"));
            }
            if !matches!(byte, b'\r' | b'\n') {
                self.line.push(byte);
                continue;
            }
            if !self.line.is_empty() {
                if let Some(data) = self.line.strip_prefix(b"data:") {
                    self.data
                        .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
                    self.data.push(b'\n');
                }
                self.line.clear();
                continue;
            }
            self.size = 0;
            if self.data.is_empty() {
                continue;
            }
            let event = serde_json::from_slice::<Event>(&self.data);
            self.data.clear();
            if let Ok(event) = event {
                match event.kind.as_str() {
                    "response.completed" => return Ok(Some("completed")),
                    "response.failed" => return Ok(Some("failed")),
                    "response.incomplete" => return Ok(Some("incomplete")),
                    _ => {}
                }
            }
        }
        Ok(None)
    }
}

pub struct Transfer {
    pub id: String,
    pub lease: Lease,
    pub permit: OwnedSemaphorePermit,
    pub start: Instant,
    pub deadline: Instant,
    pub idle: Duration,
    pub limit: usize,
    pub attempts: u8,
    pub state_sent: bool,
    pub state_present: bool,
}

impl Transfer {
    pub fn body(mut self, first: Bytes, mut stream: ByteStream) -> Body {
        // One slot bounds read-ahead. Reserve it before polling the upstream stream.
        let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(1);
        tokio::spawn(async move {
            let _permit = self.permit;
            let mut bytes_out = 0usize;
            let first_ms = self.start.elapsed().as_millis();
            let mut observer = Observer::default();
            let mut terminal = None;
            let mut pending = Some(first);
            let pump = async {
                loop {
                    let Ok(slot) = tx.reserve().await else {
                        return "disconnected";
                    };
                    let chunk = if let Some(first) = pending.take() {
                        first
                    } else {
                        let read = async {
                            loop {
                                match stream.next().await {
                                    Some(Ok(chunk)) if chunk.is_empty() => continue,
                                    other => return other,
                                }
                            }
                        };
                        match timeout(self.idle, read).await {
                            Ok(Some(Ok(chunk))) => chunk,
                            Ok(None) => return terminal.unwrap_or("early_eof"),
                            Ok(Some(Err(_))) => return "read_error",
                            Err(_) => return "idle_timeout",
                        }
                    };
                    if terminal.is_none() {
                        match observer.feed(&chunk, self.limit) {
                            Ok(Some(reason)) => {
                                self.lease.finish(reason != "completed");
                                terminal = Some(reason);
                            }
                            Ok(None) => {}
                            Err(_) => return "event_too_large",
                        }
                    }
                    bytes_out += chunk.len();
                    slot.send(Ok(chunk));
                }
            };
            let reason = tokio::select! {
                _ = tx.closed() => "disconnected",
                result = timeout_at(self.deadline, pump) => result.unwrap_or("total_timeout"),
            };
            let reason = if reason == "disconnected" {
                terminal.unwrap_or(reason)
            } else {
                reason
            };
            if !matches!(
                reason,
                "completed" | "failed" | "incomplete" | "disconnected"
            ) {
                let _ = tx.try_send(Err(io::Error::other(reason)));
            }
            println!(
                "{}",
                json!({
                    "request_id": self.id, "status": 200, "session": self.lease.session,
                    "turn_generation": self.lease.generation, "transition": self.lease.transition,
                    "state_sent": self.state_sent, "state_present": self.state_present,
                    "upstream_attempts": self.attempts,
                    "first_byte_ms": first_ms, "duration_ms": self.start.elapsed().as_millis(),
                    "bytes_out": bytes_out, "end_reason": reason,
                })
            );
        });
        Body::from_stream(ReceiverStream::new(rx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminal_across_chunks() -> io::Result<()> {
        let mut obs = Observer::default();
        for part in [
            ": hello\r\n\r\n",
            "data: {\"type\":\"delta\",\"text\":\"response.completed\"}\n\n",
            "data: {\"type\":\r",
            "\ndata: \"response.compl",
            "eted\"}\r\n",
        ] {
            assert_eq!(obs.feed(part.as_bytes(), 256)?, None);
        }
        assert_eq!(obs.feed(b"\r\n", 256)?, Some("completed"));
        assert!(obs.feed(b"12345", 4).is_err());
        Ok(())
    }
}
