//! Side effects that input handlers ask the event loop to perform.
//!
//! Handlers only decide what has to happen: they never call a harness, open a URL or write to the
//! clipboard themselves. The event loop performs the returned [`Effect`]s in order, because it
//! owns the harness set and the async context.

use std::{collections::VecDeque, future::Future, pin::Pin};

use t2code_app::threads::HarnessThreadListResult;
use t2code_harness::{ApprovalDecision, ElicitationAction, ElicitationRequest, HarnessSet};

use crate::{
    Tui, load_models, load_threads,
    threads::{ThreadAction, actions::ThreadActionOutcome, models::HarnessCatalogResult},
    toast::Toast,
};

/// What the event loop tells an input handler about the state of the app.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct InputContext {
    /// A thread action is in flight, so bindings that would start another one decline. Moving
    /// the selection, scrolling, quitting and copying keep working.
    pub(crate) busy: bool,
}

/// A side effect an input handler asks the event loop to perform.
#[derive(Debug, PartialEq)]
pub(crate) enum Effect {
    /// Lists threads from every harness again.
    RefreshThreads,
    /// Lists models from every harness again.
    RefreshModels,
    /// Shows `toast`, dropping the oldest one when the screen is full.
    Toast(Toast),
    /// Runs a thread action against the harness set.
    ThreadAction(ThreadAction),
    /// Answers the pending approval with `id`.
    RespondToApproval {
        id: String,
        decision: ApprovalDecision,
    },
    /// Answers the pending elicitation with `id`.
    RespondToElicitation {
        id: String,
        action: ElicitationAction,
    },
    /// Sends the prompt in the composer.
    SubmitPrompt,
    /// Opens `url` in the default browser. When `elicitation` is set, the outcome is reported to
    /// that request's prompt instead of a toast.
    OpenUrl {
        url: String,
        elicitation: Option<ElicitationRequest>,
    },
    /// Writes the composer content to the focused thread's draft file.
    SaveDraft,
    /// Puts `text` on the clipboard.
    CopyToClipboard(String),
    /// Leaves the app.
    Quit,
}

/// Result of work an [`Effect`] started.
pub(crate) enum WorkOutcome {
    /// The first thread listing, shown before the thread menu appears.
    InitialThreads(Vec<HarnessThreadListResult>),
    /// A thread listing requested by [`Effect::RefreshThreads`].
    Threads(Vec<HarnessThreadListResult>),
    /// A model listing requested by [`Effect::RefreshModels`].
    Models(Vec<HarnessCatalogResult>),
    /// A thread action that had to wait on a harness.
    ThreadAction(Box<ThreadActionOutcome>),
}

/// Work started by an effect, awaited by the event loop while it keeps handling input.
pub(crate) type PendingWork<'a> = Pin<Box<dyn Future<Output = WorkOutcome> + 'a>>;

/// Work that is still running.
#[derive(Default)]
pub(crate) struct Slots<'a> {
    pub(crate) threads: Option<PendingWork<'a>>,
    pub(crate) models: Option<PendingWork<'a>>,
    /// Occupied while a thread is created, opened or archived. Makes the loop report `busy`.
    pub(crate) action: Option<PendingWork<'a>>,
}

impl Slots<'_> {
    /// Waits for every running work item and applies its result.
    #[cfg(test)]
    pub(crate) async fn finish(&mut self, ui: &mut Tui) {
        if let Some(work) = self.threads.take() {
            ui.finish_work(work.await);
        }
        if let Some(work) = self.models.take() {
            ui.finish_work(work.await);
        }
        if let Some(work) = self.action.take() {
            ui.finish_work(work.await);
        }
    }
}

/// Performs `effects` in order and returns whether the app should quit.
///
/// Work that waits on a harness goes into `slots` instead of being awaited, so the loop keeps
/// handling input while it runs. A refresh requested while one is already running is dropped.
pub(crate) async fn perform<'a, H: HarnessSet + ?Sized>(
    ui: &mut Tui,
    effects: impl IntoIterator<Item = Effect>,
    harnesses: &'a H,
    slots: &mut Slots<'a>,
) -> bool {
    let mut queue = effects.into_iter().collect::<VecDeque<_>>();
    while let Some(effect) = queue.pop_front() {
        match effect {
            Effect::RefreshThreads => {
                if slots.threads.is_some() {
                    continue;
                }
                let working_dir = ui.app.working_dir().to_path_buf();
                ui.app.mark_threads_loading();
                slots.threads = Some(Box::pin(async move {
                    WorkOutcome::Threads(load_threads(working_dir, harnesses).await)
                }));
            }
            Effect::RefreshModels => {
                if slots.models.is_some() {
                    continue;
                }
                let working_dir = ui.app.working_dir().to_path_buf();
                slots.models = Some(Box::pin(async move {
                    WorkOutcome::Models(load_models(working_dir, harnesses).await)
                }));
            }
            Effect::Toast(toast) => ui.toasts.push(toast),
            Effect::ThreadAction(action) => {
                // The busy flag keeps handlers from asking for a second action while
                // `slots.action` is still occupied.
                if matches!(action, ThreadAction::Archive(_)) {
                    // A listing that is still running would add the thread back.
                    slots.threads = None;
                }
                if let Some(pending) = ui.start_thread_action(action, harnesses).await {
                    slots.action = Some(Box::pin(async move {
                        WorkOutcome::ThreadAction(Box::new(pending.await))
                    }));
                }
            }
            Effect::RespondToApproval { id, decision } => {
                if let Err(error) = ui.app.respond_to_approval(id, decision).await {
                    ui.toasts.error(error.to_string());
                }
            }
            Effect::RespondToElicitation { id, action } => {
                if let Err(error) = ui.app.respond_to_elicitation(id, action).await {
                    ui.toasts.error(error.to_string());
                }
            }
            Effect::SubmitPrompt => {
                queue.extend(ui.submit_prompt(harnesses).await);
            }
            Effect::OpenUrl { url, elicitation } => ui.open_url(&url, elicitation.as_ref()),
            Effect::SaveDraft => ui.save_current_draft(),
            Effect::CopyToClipboard(text) => ui.copy_to_clipboard(&text),
            Effect::Quit => return true,
        }
    }
    false
}

/// Performs `effects` and waits for the work they start.
///
/// The test seam uses this so a test can dispatch one event and see its full result.
#[cfg(test)]
pub(crate) async fn perform_all<H: HarnessSet + ?Sized>(
    ui: &mut Tui,
    effects: Vec<Effect>,
    harnesses: &H,
) -> bool {
    let mut slots = Slots::default();
    let quit = perform(ui, effects, harnesses, &mut slots).await;
    slots.finish(ui).await;
    quit
}

impl Tui {
    /// Applies the result of work started by an effect.
    pub(crate) fn finish_work(&mut self, outcome: WorkOutcome) {
        match outcome {
            WorkOutcome::InitialThreads(results) => self.finish_thread_refresh(results, false),
            WorkOutcome::Threads(results) => self.finish_thread_refresh(results, true),
            WorkOutcome::Models(results) => {
                self.threads.models.apply_catalogs(results, &mut self.app)
            }
            WorkOutcome::ThreadAction(outcome) => self.finish_thread_action(*outcome),
        }
    }
}
