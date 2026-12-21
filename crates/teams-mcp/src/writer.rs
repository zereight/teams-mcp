//! Sends what agents write. There is no window to review a draft in, so each draft is shown in a
//! macOS dialog with Send and Discard; conversations named with `--write-direct` skip the dialog.
//!
//! The send itself follows rusty-teams' `teams-probe send` and `react` (crates/cli, MIT,
//! (c) Daniel Däschle): a channel takes a post or a thread reply, a chat takes a message.

use std::collections::BTreeSet;
use std::sync::Arc;

use mcp::{AgentHub, Outcome, Proposal, ReactionOutcome, ReactionProposal, UiEvent};
use store::{MessageRecord, Store};
use teams_core::{Draft, MentionInput, MessageExtras, SyncEngine};
use tokio::sync::mpsc::UnboundedReceiver;

/// How long a dialog waits before the draft is discarded.
const DIALOG_SECONDS: u32 = 600;
const DIALOG_TEXT_CHARACTERS: usize = 1500;
const EXCERPT_CHARACTERS: usize = 200;

#[derive(Clone)]
pub struct Writer {
    pub hub: Arc<AgentHub>,
    pub engine: Arc<SyncEngine>,
    pub store: Arc<Store>,
    /// Conversations whose drafts go out without the dialog.
    pub direct: Arc<BTreeSet<String>>,
}

pub async fn run(writer: Writer, mut events: UnboundedReceiver<UiEvent>) {
    while let Some(event) = events.recv().await {
        match event {
            UiEvent::ProposalChanged(proposal) => {
                let writer = writer.clone();
                tokio::spawn(async move { writer.message(proposal).await });
            }
            UiEvent::ReactionProposalChanged(reaction) => {
                let writer = writer.clone();
                tokio::spawn(async move { writer.reaction(reaction).await });
            }
            _ => {}
        }
    }
}

impl Writer {
    fn skips_dialog(&self, conversation_id: &str, direct: bool) -> bool {
        direct || self.direct.contains(conversation_id)
    }

    /// A newer draft for the same conversation replaces this one; then there is nothing to send.
    fn still_pending(&self, proposal: &Proposal) -> bool {
        self.hub
            .pending_proposal(&proposal.conversation_id)
            .is_some_and(|pending| pending.id == proposal.id)
    }

    async fn message(&self, proposal: Proposal) {
        let title = self.title(&proposal.conversation_id);
        if !proposal.images.is_empty() {
            eprintln!("teams-mcp: draft for {title} discarded: images are not supported yet");
            self.hub.resolve(&proposal.id, Outcome::Discarded);
            return;
        }
        if !self.skips_dialog(&proposal.conversation_id, proposal.direct) {
            let body = format!(
                "To: {title}\n\n{}",
                clip(&proposal.text, DIALOG_TEXT_CHARACTERS)
            );
            if !approve(&body, "teams-mcp: send this message?", "Send").await {
                if self.hub.resolve(&proposal.id, Outcome::Discarded) {
                    eprintln!("teams-mcp: draft for {title} discarded");
                }
                return;
            }
        }
        if !self.still_pending(&proposal) {
            return;
        }
        match self.send(&proposal).await {
            Ok(message_id) => {
                self.hub.resolve(&proposal.id, Outcome::Sent);
                eprintln!("teams-mcp: sent to {title} ({message_id})");
            }
            Err(error) => {
                self.hub.resolve(&proposal.id, Outcome::Discarded);
                eprintln!("teams-mcp: could not send to {title}: {error}");
            }
        }
    }

    async fn send(&self, proposal: &Proposal) -> Result<String, String> {
        let conversation_id = proposal.conversation_id.as_str();
        let html = Draft::from_markdown(&proposal.text).to_html();
        let mentions: Vec<MentionInput> = proposal
            .mentions
            .iter()
            .map(|mention| MentionInput::user(&mention.user_id, &mention.name))
            .collect();
        let extras = MessageExtras::default();
        let in_channel = self.store.channel(conversation_id).ok().flatten().is_some();
        let record = match (in_channel, proposal.reply_to_message_id.as_deref()) {
            (true, Some(message_id)) => {
                // A reply goes into the thread of the message it answers.
                let target = self.cached_message(conversation_id, message_id).await?;
                let thread_root = target.reply_to_id.unwrap_or(target.message_id);
                self.engine
                    .send_message_with_extras(
                        conversation_id,
                        &html,
                        Some(&thread_root),
                        &mentions,
                        &extras,
                    )
                    .await
            }
            (true, None) => {
                self.engine
                    .post_to_channel_with_extras(
                        conversation_id,
                        &html,
                        proposal.subject.as_deref(),
                        &mentions,
                        &extras,
                    )
                    .await
            }
            // In a chat the message is sent flat; the quote of the answered message is left out.
            (false, _) => {
                self.engine
                    .send_message_with_extras(conversation_id, &html, None, &mentions, &extras)
                    .await
            }
        };
        record
            .map(|record| record.message_id)
            .map_err(|error| error.to_string())
    }

    async fn reaction(&self, reaction: ReactionProposal) {
        let title = self.title(&reaction.conversation_id);
        let target = self
            .cached_message(&reaction.conversation_id, &reaction.message_id)
            .await;
        let Ok(target) = target else {
            self.hub
                .resolve_reaction(&reaction.id, ReactionOutcome::Stale);
            return;
        };
        if !self.skips_dialog(&reaction.conversation_id, reaction.direct) {
            let excerpt = clip(&store::plain_text(&target.body_html), EXCERPT_CHARACTERS);
            let body = format!("In: {title}\n\nReact {} to:\n{excerpt}", reaction.emoji);
            if !approve(&body, "teams-mcp: add this reaction?", "React").await {
                self.hub
                    .resolve_reaction(&reaction.id, ReactionOutcome::Discarded);
                return;
            }
        }
        // Teams stores the heart with its variation selector.
        let emoji = match reaction.emoji.as_str() {
            "\u{2764}" => "\u{2764}\u{FE0F}",
            other => other,
        };
        match self
            .engine
            .set_reaction(&reaction.conversation_id, &reaction.message_id, emoji)
            .await
        {
            Ok(()) => {
                self.hub
                    .resolve_reaction(&reaction.id, ReactionOutcome::Accepted);
                eprintln!("teams-mcp: reacted {emoji} in {title}");
            }
            Err(error) => {
                self.hub
                    .resolve_reaction(&reaction.id, ReactionOutcome::Discarded);
                eprintln!("teams-mcp: could not react in {title}: {error}");
            }
        }
    }

    /// A thread reply and a reaction need the cached record of the message they point at.
    async fn cached_message(
        &self,
        conversation_id: &str,
        message_id: &str,
    ) -> Result<MessageRecord, String> {
        let lookup = || {
            self.store
                .messages_by_id(conversation_id, &[message_id.to_owned()])
                .ok()
                .and_then(|mut found| found.remove(message_id))
                .filter(|record| !record.deleted)
        };
        if let Some(record) = lookup() {
            return Ok(record);
        }
        let _ = self.engine.fetch_newer(conversation_id).await;
        lookup().ok_or_else(|| format!("message {message_id} is not among the cached messages"))
    }

    fn title(&self, conversation_id: &str) -> String {
        if let Ok(Some(channel)) = self.store.channel(conversation_id) {
            let team = self
                .store
                .team(&channel.team_id)
                .ok()
                .flatten()
                .map(|team| team.name);
            return match team {
                Some(team) => format!("{team} / {}", channel.name),
                None => channel.name,
            };
        }
        match self.store.chat(conversation_id) {
            Ok(Some(chat)) if !chat.title.trim().is_empty() => chat.title,
            Ok(Some(chat)) if !chat.member_summary.trim().is_empty() => chat.member_summary,
            _ => conversation_id.to_owned(),
        }
    }
}

fn clip(text: &str, characters: usize) -> String {
    let mut clipped: String = text.chars().take(characters).collect();
    if text.chars().count() > characters {
        clipped.push('…');
    }
    clipped
}

/// Asks the person at the computer. Only an explicit click on `action` counts: closing the
/// dialog, Escape, and the timeout all discard.
#[cfg(target_os = "macos")]
async fn approve(body: &str, title: &str, action: &str) -> bool {
    // The texts are passed as arguments, never spliced into the script.
    const SCRIPT: &str = r#"on run argv
    tell me to activate
    set answer to display dialog (item 1 of argv) with title (item 2 of argv) buttons {"Discard", (item 3 of argv)} cancel button "Discard" with icon note giving up after (item 4 of argv as integer)
    if gave up of answer then return "timeout"
    return button returned of answer
end run"#;
    let output = tokio::process::Command::new("/usr/bin/osascript")
        .args(["-e", SCRIPT, "--", body, title, action])
        .arg(DIALOG_SECONDS.to_string())
        .output()
        .await;
    match output {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim() == action
        }
        _ => false,
    }
}

#[cfg(not(target_os = "macos"))]
async fn approve(_body: &str, _title: &str, _action: &str) -> bool {
    eprintln!(
        "teams-mcp: the review dialog exists on macOS only; name the conversation with --write-direct to send without it"
    );
    false
}
