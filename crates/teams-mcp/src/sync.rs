//! Keeps the cache current without a window: the sidebar on a timer, messages as the live
//! socket announces them, and a note to waiting agents for each new message.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chatsvc::realtime::{EventKind, Realtime, RealtimeEvent, StatusKind};
use chrono::{DateTime, Utc};
use mcp::AgentHub;
use store::Store;
use teams_core::{CoreEvent, SyncEngine};
use tokio::sync::broadcast::error::RecvError;

const SIDEBAR_EVERY: Duration = Duration::from_secs(5 * 60);
const RESTART_MIN: Duration = Duration::from_secs(2);
const RESTART_MAX: Duration = Duration::from_secs(30);
/// The cache starts empty: fetch the messages of this many most recently active conversations.
const WARM_CONVERSATIONS: usize = 40;
const NEW_MESSAGE_BATCH: usize = 50;
const PREVIEW_CHARACTERS: usize = 200;
const META_USER_ID: &str = "me_user_id";
const NOTES_CONVERSATION: &str = "48:notes";

pub async fn sidebar_loop(engine: Arc<SyncEngine>) {
    let mut warmed = false;
    let mut retry = RESTART_MIN;
    loop {
        match engine.refresh_sidebar().await {
            Ok(summary) => {
                eprintln!(
                    "teams-mcp: synced {} chats, {} teams, {} channels",
                    summary.chats, summary.teams, summary.channels
                );
                if !warmed {
                    warmed = true;
                    warm(&engine).await;
                }
            }
            Err(error) => {
                // Before the sign-in every sync fails: try again soon, not after the full interval.
                eprintln!("teams-mcp: sync failed: {error}");
                tokio::time::sleep(retry).await;
                retry = (retry * 2).min(RESTART_MAX);
                continue;
            }
        }
        retry = RESTART_MIN;
        tokio::time::sleep(SIDEBAR_EVERY).await;
    }
}

async fn warm(engine: &SyncEngine) {
    let Ok(sidebar) = engine.sidebar() else {
        return;
    };
    let mut recent: Vec<(DateTime<Utc>, String)> = sidebar
        .chats
        .into_iter()
        .filter_map(|chat| Some((chat.last_message_at?, chat.id)))
        .chain(
            sidebar
                .teams
                .into_iter()
                .flat_map(|team| team.channels)
                .filter_map(|channel| Some((channel.last_message_at?, channel.id))),
        )
        .collect();
    recent.sort_by(|left, right| right.0.cmp(&left.0));
    let mut fetched = 0;
    for (_, conversation_id) in recent.into_iter().take(WARM_CONVERSATIONS) {
        if engine.fetch_newer(&conversation_id).await.is_ok() {
            fetched += 1;
        }
    }
    eprintln!("teams-mcp: loaded the messages of {fetched} recent conversations");
}

pub async fn realtime_loop(engine: Arc<SyncEngine>) {
    let mut backoff = RESTART_MIN;
    loop {
        match Realtime::start(engine.remote().session()).await {
            Ok(mut realtime) => {
                backoff = RESTART_MIN;
                eprintln!("teams-mcp: live connection open");
                while let Some(event) = realtime.recv().await {
                    handle(&engine, event);
                }
                eprintln!("teams-mcp: live connection ended, reconnecting");
            }
            Err(error) => eprintln!("teams-mcp: live connection failed: {error}"),
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(RESTART_MAX);
    }
}

fn handle(engine: &Arc<SyncEngine>, event: RealtimeEvent) {
    match event {
        RealtimeEvent::Message(event) => {
            if !matches!(
                event.kind,
                EventKind::NewMessage | EventKind::MessageUpdate | EventKind::ThreadUpdate
            ) {
                return;
            }
            let Some(conversation_id) = event.conversation_id else {
                return;
            };
            // `48:` streams are notifications and call logs, except the chat with yourself.
            if conversation_id.starts_with("48:") && conversation_id != NOTES_CONVERSATION {
                return;
            }
            let engine = Arc::clone(engine);
            tokio::spawn(async move {
                if let Err(error) = engine.fetch_newer(&conversation_id).await {
                    eprintln!("teams-mcp: could not fetch {conversation_id}: {error}");
                }
            });
        }
        RealtimeEvent::Status(status)
            if matches!(status.kind, StatusKind::Disconnected | StatusKind::Error) =>
        {
            eprintln!("teams-mcp: live {:?} {}", status.kind, status.detail);
        }
        _ => {}
    }
}

/// Tells the hub about each message stored after the server started, so `wait_for_event` wakes.
pub async fn announce_loop(engine: Arc<SyncEngine>, hub: Arc<AgentHub>, store: Arc<Store>) {
    let started_at = Utc::now();
    let mut watermarks: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut events = engine.subscribe();
    loop {
        let conversation_id = match events.recv().await {
            Ok(CoreEvent::MessagesChanged { conversation_id }) => conversation_id,
            Ok(_) | Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => return,
        };
        let my_id = store.meta(META_USER_ID).ok().flatten();
        let watermark = watermarks
            .entry(conversation_id.clone())
            .or_insert(started_at);
        loop {
            let Ok(messages) =
                store.messages_after(&conversation_id, *watermark, NEW_MESSAGE_BATCH)
            else {
                break;
            };
            let batch_full = messages.len() == NEW_MESSAGE_BATCH;
            for message in messages {
                *watermark = (*watermark).max(message.created_at);
                if message.deleted {
                    continue;
                }
                let sender_is_me = my_id.is_some() && message.sender_id == my_id;
                let preview: String = store::plain_text(&message.body_html)
                    .chars()
                    .take(PREVIEW_CHARACTERS)
                    .collect();
                hub.message_arrived(
                    &conversation_id,
                    &message.message_id,
                    sender_is_me,
                    message.created_at,
                    message.sender_name,
                    &preview,
                );
            }
            if !batch_full {
                break;
            }
        }
    }
}
