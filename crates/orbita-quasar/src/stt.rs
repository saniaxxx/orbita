//! Streaming STT client for the GigaAM service (`STT_GIGAAM_URL`).
//!
//! Protocol (matches `crates/orbita-asr`'s server):
//!   1. open a WebSocket;
//!   2. send `{"sample_rate":16000}` as a text frame;
//!   3. send PCM16 little-endian mono binary frames;
//!   4. receive JSON transcripts:
//!      `{"end_of_utt":bool,"text":str,"result_type":"partial|final",...}`.
//!
//! One connection carries one utterance. The service decides end of speech
//! with its VAD; a `final` transcript ends the session.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::{
    sync::mpsc,
    time::{Instant, timeout, timeout_at},
};
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// The only sample rate the ASR service accepts.
pub const SAMPLE_RATE: u32 = 16_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SttEvent {
    /// Interim recognition; the station may display it.
    Partial(String),
    /// Final recognition for this utterance.
    Final(String),
    /// No more events will come for this utterance.
    Ended,
}

#[derive(Debug, Clone)]
pub struct SttConfig {
    pub url: String,
    pub connect_timeout: Duration,
    /// How long to wait for a final transcript after the client stopped
    /// sending audio and closed the stream.
    pub final_timeout: Duration,
}

#[derive(Debug, Deserialize)]
struct TranscriptEvent {
    #[serde(default)]
    end_of_utt: bool,
    #[serde(default)]
    text: String,
    #[serde(default)]
    result_type: String,
}

impl TranscriptEvent {
    fn into_event(self) -> Option<SttEvent> {
        let text = self.text.trim().to_owned();
        if self.end_of_utt || self.result_type == "final" {
            return Some(SttEvent::Final(text));
        }
        if text.is_empty() {
            None
        } else {
            Some(SttEvent::Partial(text))
        }
    }
}

const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug)]
enum Incoming {
    Event(SttEvent),
    Ignored,
    Closed,
}

/// Runs one STT session until a final transcript (or a give-up timeout).
///
/// `audio_rx` yields PCM16 mono chunks. Dropping the sender is the "finish"
/// signal: the function closes the STT socket, waits up to
/// [`SttConfig::final_timeout`] for the last transcript and then exits.
pub async fn run_stt(
    config: SttConfig,
    mut audio_rx: mpsc::UnboundedReceiver<Vec<i16>>,
    events: mpsc::UnboundedSender<Result<SttEvent, String>>,
) {
    let url = config.url.clone();
    let socket = match timeout(
        config.connect_timeout,
        tokio_tungstenite::connect_async(url.as_str()),
    )
    .await
    {
        Err(_) => {
            let _ = events.send(Err(format!("STT connect to {url} timed out")));
            return;
        }
        Ok(Err(error)) => {
            let _ = events.send(Err(format!("connecting to STT {url}: {error}")));
            return;
        }
        Ok(Ok((socket, _response))) => socket,
    };

    tracing::debug!("STT connected");
    let (mut sink, mut stream) = socket.split();
    let config_message = serde_json::json!({"sample_rate": SAMPLE_RATE});
    if let Err(error) = sink
        .send(WsMessage::Text(config_message.to_string().into()))
        .await
    {
        let _ = events.send(Err(format!("sending the STT config: {error}")));
        return;
    }

    let mut input_open = true;
    let mut deadline: Option<Instant> = None;

    loop {
        let incoming = if input_open {
            tokio::select! {
                audio = audio_rx.recv() => {
                    match audio {
                        Some(pcm) => {
                            let bytes = pcm16_to_le_bytes(&pcm);
                            if let Err(error) = sink.send(WsMessage::Binary(bytes.into())).await {
                                let _ = events.send(Err(format!("sending audio to STT: {error}")));
                                return;
                            }
                            continue;
                        }
                        None => {
                            // The station stops sending audio at the end of
                            // the utterance, but closing the STT socket here
                            // makes it finalize before the tail of the phrase
                            // has been processed. Keep the socket open and
                            // let GigaAM's VAD/EOU produce the final; the
                            // deadline below still bounds the wait.
                            input_open = false;
                            deadline = Some(Instant::now() + config.final_timeout);
                            continue;
                        }
                    }
                }
                message = stream.next() => parse_incoming(message),
            }
        } else {
            let Some(deadline) = deadline else {
                break;
            };
            match timeout_at(deadline, stream.next()).await {
                Err(_) => Incoming::Closed,
                Ok(message) => parse_incoming(message),
            }
        };

        match incoming {
            Incoming::Event(SttEvent::Partial(text)) => {
                if events.send(Ok(SttEvent::Partial(text))).is_err() {
                    return;
                }
            }
            Incoming::Event(SttEvent::Final(text)) => {
                let _ = events.send(Ok(SttEvent::Final(text)));
                let _ = events.send(Ok(SttEvent::Ended));
                // Say goodbye: a dropped socket is a warning in the ASR log.
                let _ = timeout(CLOSE_TIMEOUT, sink.close()).await;
                return;
            }
            Incoming::Event(SttEvent::Ended) => {
                let _ = events.send(Ok(SttEvent::Ended));
                if !input_open {
                    return;
                }
            }
            Incoming::Ignored => {}
            Incoming::Closed => {
                let _ = events.send(Ok(SttEvent::Ended));
                return;
            }
        }
    }
}

fn parse_incoming(
    message: Option<Result<WsMessage, tokio_tungstenite::tungstenite::Error>>,
) -> Incoming {
    match message {
        None => Incoming::Closed,
        Some(Err(error)) => {
            tracing::warn!(%error, "STT websocket receive failed");
            Incoming::Closed
        }
        Some(Ok(WsMessage::Text(text))) => match serde_json::from_str::<TranscriptEvent>(&text) {
            Ok(event) => event
                .into_event()
                .map_or(Incoming::Ignored, Incoming::Event),
            Err(error) => {
                tracing::warn!(%error, %text, "invalid STT transcript");
                Incoming::Ignored
            }
        },
        Some(Ok(WsMessage::Close(_))) => Incoming::Closed,
        Some(Ok(WsMessage::Ping(payload))) => {
            tracing::trace!(bytes = payload.len(), "STT ping");
            Incoming::Ignored
        }
        Some(Ok(_)) => Incoming::Ignored,
    }
}

fn pcm16_to_le_bytes(pcm: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(pcm.len() * 2);
    for sample in pcm {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_socket_is_closed_properly_after_the_final() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            socket.next().await.unwrap().unwrap(); // config
            let last = r#"{"end_of_utt":true,"text":"привет","result_type":"final"}"#;
            socket.send(WsMessage::Text(last.into())).await.unwrap();
            socket.next().await
        });
        let config = SttConfig {
            url,
            connect_timeout: Duration::from_secs(2),
            final_timeout: Duration::from_secs(2),
        };
        let (_audio, audio_rx) = mpsc::unbounded_channel();
        let (events, mut received) = mpsc::unbounded_channel();
        run_stt(config, audio_rx, events).await;
        assert_eq!(
            received.recv().await,
            Some(Ok(SttEvent::Final("привет".to_owned())))
        );
        assert!(matches!(
            server.await.unwrap(),
            Some(Ok(WsMessage::Close(_)))
        ));
    }

    #[test]
    fn parses_partial_and_final_transcripts() {
        let partial: TranscriptEvent = serde_json::from_str(
            r#"{"end_of_utt":false,"text":"Алиса, при","result_type":"partial"}"#,
        )
        .unwrap();
        assert_eq!(
            partial.into_event(),
            Some(SttEvent::Partial("Алиса, при".to_owned()))
        );

        let final_event: TranscriptEvent = serde_json::from_str(
            r#"{"end_of_utt":true,"text":"Алиса, привет","result_type":"final"}"#,
        )
        .unwrap();
        assert_eq!(
            final_event.into_event(),
            Some(SttEvent::Final("Алиса, привет".to_owned()))
        );
    }

    #[test]
    fn drops_empty_partials() {
        let event: TranscriptEvent =
            serde_json::from_str(r#"{"end_of_utt":false,"text":"  "}"#).unwrap();
        assert_eq!(event.into_event(), None);
    }

    #[test]
    fn pcm_is_little_endian() {
        assert_eq!(
            pcm16_to_le_bytes(&[0x0102, -2]),
            vec![0x02, 0x01, 0xfe, 0xff]
        );
    }
}
