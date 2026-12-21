//! What the MCP tools read from: the local cache, and the sync engine for what the cache lacks.
//!
//! Follows rusty-teams' `AppSource` (crates/app-state/src/agent_api/source.rs, MIT,
//! (c) Daniel Däschle) without the window. Creating meetings is left out: this build is read-only.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chatsvc::{Calendar, Transcripts};
use chrono::{DateTime, Utc};
use mcp::{
    BusySlot, EncodedImage, Meeting, MessageExtras, PersonAvailability, SourceError, SourceFuture,
    TeamsSource, Transcript, TranscriptTurn,
};
use store::{MessageRecord, Store};
use teams_core::{CoreEvent, SyncEngine};

use crate::extras::{image_kind, message_extras};
use crate::image_scale::downscale;

const IMAGE_WAIT: Duration = Duration::from_secs(10);
const META_USER_ID: &str = "me_user_id";

pub struct HeadlessSource {
    store: Arc<Store>,
    engine: OnceLock<Arc<SyncEngine>>,
}

impl HeadlessSource {
    pub fn new(store: Arc<Store>) -> Self {
        HeadlessSource {
            store,
            engine: OnceLock::new(),
        }
    }

    /// The engine arrives once the Teams session is signed in; until then tools answer from the cache.
    pub fn set_engine(&self, engine: Arc<SyncEngine>) {
        let _ = self.engine.set(engine);
    }

    fn engine(&self) -> Result<&Arc<SyncEngine>, SourceError> {
        self.engine.get().ok_or(SourceError::NotConnected)
    }
}

fn failed(error: impl std::fmt::Display) -> SourceError {
    SourceError::Failed(error.to_string())
}

impl TeamsSource for HeadlessSource {
    fn store(&self) -> Result<Arc<Store>, SourceError> {
        Ok(self.store.clone())
    }

    fn me_id(&self) -> Option<String> {
        self.store.meta(META_USER_ID).ok().flatten()
    }

    fn message_extras(&self, message: &MessageRecord, my_user_id: Option<&str>) -> MessageExtras {
        let mut extras = message_extras(message, my_user_id);
        let unnamed: Vec<String> = extras
            .forwarded
            .iter()
            .filter(|forward| forward.sender.is_none())
            .filter_map(|forward| forward.sender_id.clone())
            .collect();
        let names = self.store.display_names(&unnamed).unwrap_or_default();
        for forward in &mut extras.forwarded {
            if forward.sender.is_none() {
                forward.sender = forward
                    .sender_id
                    .as_ref()
                    .and_then(|sender_id| names.get(sender_id).cloned());
            }
        }
        extras
    }

    fn image_dimensions(&self, bytes: &[u8]) -> Option<(u32, u32)> {
        image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .ok()?
            .into_dimensions()
            .ok()
    }

    fn rendered_text(&self, markdown: &str) -> String {
        teams_core::Draft::from_markdown(markdown).text().to_owned()
    }

    fn plain_mention_spans(
        &self,
        markdown: &str,
        names: &[String],
        ignore_case: bool,
    ) -> Vec<Vec<std::ops::Range<usize>>> {
        let draft = teams_core::Draft::from_markdown(markdown);
        names
            .iter()
            .map(|name| teams_core::plain_mention_spans(&draft, name, ignore_case))
            .collect()
    }

    fn reaction_supported(&self, emoji: &str) -> bool {
        chatsvc::emotion_key(emoji).is_some()
    }

    fn image<'a>(
        &'a self,
        message: &'a MessageRecord,
        image_id: &'a str,
        max_edge: u32,
    ) -> SourceFuture<'a, EncodedImage> {
        Box::pin(async move {
            let engine = self.engine()?;
            let image = teams_core::images(message)
                .into_iter()
                .find(|image| image.id == image_id)
                .ok_or_else(|| SourceError::Failed(format!("unknown image_id {image_id}")))?;
            let mut events = engine.subscribe();
            if engine.image(image.key()).is_none() {
                engine
                    .fetch_image(&image)
                    .await
                    .map_err(|error| failed(format!("image could not be fetched: {error}")))?;
            }
            let stored = match engine.image(image.key()) {
                Some(stored) => stored,
                None => {
                    wait_for_image(&mut events, image.key()).await;
                    engine.image(image.key()).ok_or_else(|| {
                        SourceError::Failed("the image is still loading, try again".to_owned())
                    })?
                }
            };
            let kind = image.kind();
            let scaled = tokio::task::spawn_blocking(move || downscale(&stored.bytes, max_edge))
                .await
                .map_err(failed)?
                .map_err(SourceError::Failed)?;
            Ok(EncodedImage {
                bytes: scaled.bytes,
                mime_type: scaled.mime_type.to_owned(),
                kind: image_kind(kind),
                alt: image.alt,
                width: scaled.width,
                height: scaled.height,
            })
        })
    }

    fn refresh_recent(&self, conversation_ids: Vec<String>) -> SourceFuture<'_, ()> {
        Box::pin(async move {
            let engine = self.engine()?;
            for conversation_id in conversation_ids {
                let _ = engine.fetch_newer(&conversation_id).await;
            }
            Ok(())
        })
    }

    fn calendar(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> SourceFuture<'_, Vec<Meeting>> {
        Box::pin(async move {
            let calendar = Calendar::new(self.engine()?.remote().session());
            let events = calendar.calendar_view(start, end).await.map_err(failed)?;
            Ok(events
                .into_iter()
                .filter(|event| !event.cancelled)
                .map(|event| Meeting {
                    title: event.subject,
                    start: event.start,
                    end: event.end,
                    all_day: event.all_day,
                    organizer: event.organizer_name,
                    join_url: event.join_url,
                    meeting_chat_id: event.thread_id,
                })
                .collect())
        })
    }

    fn availability(
        &self,
        emails: Vec<String>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> SourceFuture<'_, Vec<PersonAvailability>> {
        Box::pin(async move {
            let calendar = Calendar::new(self.engine()?.remote().session());
            let schedules = calendar
                .schedules(&emails, start, end)
                .await
                .map_err(failed)?;
            Ok(schedules
                .into_iter()
                .map(|schedule| PersonAvailability {
                    email: schedule.email,
                    busy: schedule
                        .busy
                        .into_iter()
                        .map(|slot| BusySlot {
                            start: slot.start,
                            end: slot.end,
                            status: slot.status,
                        })
                        .collect(),
                    error: schedule.error,
                })
                .collect())
        })
    }

    fn transcript<'a>(&'a self, meeting_chat_id: &'a str) -> SourceFuture<'a, Transcript> {
        Box::pin(async move {
            let engine = self.engine()?;
            let transcript = Transcripts::new(engine.remote().session())
                .for_meeting_chat(meeting_chat_id)
                .await
                .map_err(failed)?;
            Ok(Transcript {
                recording_name: transcript.recording_name,
                created_at: transcript.created_at,
                turns: transcript
                    .turns
                    .into_iter()
                    .map(|turn| TranscriptTurn {
                        speaker: turn.speaker,
                        start_seconds: turn.start_seconds,
                        end_seconds: turn.end_seconds,
                        text: turn.text,
                    })
                    .collect(),
            })
        })
    }
}

async fn wait_for_image(events: &mut tokio::sync::broadcast::Receiver<CoreEvent>, key: &str) {
    let _ = tokio::time::timeout(IMAGE_WAIT, async {
        loop {
            match events.recv().await {
                Ok(CoreEvent::ImagesChanged { keys }) if keys.iter().any(|known| known == key) => {
                    return;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                _ => {}
            }
        }
    })
    .await;
}
