//! An archive or a deletion: its plan, the user's confirmation, its progress and its results.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{Receiver, TryRecvError, channel},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use eframe::egui::{
    self, Color32, FontId, Id, Key, Rect, RichText, Sense, Ui, UiBuilder, ViewportCommand, pos2,
    vec2,
};

use super::{
    fonts, icons,
    screen::{World, name, problem},
    theme,
    view::{count_text, date_text, kept_text, path_text, session_name, size_text},
    widgets,
};
use crate::{
    execute::{
        self, Access, EffectResult, ItemResult, Status, TIMEOUT, batch_execution::RemainingBatch,
    },
    inventory::{self, Cache, key},
    model::{Provider, Session, Subject},
    plan::{
        self, Acknowledgement, BlockReason, Contents, MemoryEffect, Method, Operation, Plan,
        PlannedSession, Role, SharedEffect,
        batch::{Choice, Selection, Whole},
        check_paths, explain_blocks,
    },
};

/// From here on, a deletion needs an extra acknowledgement.
const LARGE_COUNT: usize = 20;
const LARGE_SIZE: u64 = 1 << 30;
/// Of what the modal shows, without its margins. It fits in the smallest window.
const WIDTH: f32 = 560.0;
/// Seconds before a new plan can be confirmed. The button can appear where the main screen's
/// "Delete" was, and a double click there must not confirm.
const CONFIRM_DELAY: f64 = 0.5;

const TAKES_TIME: &str =
    "Each item is checked before and after it changes, so a large batch can take minutes.";

/// What the user asked for.
#[derive(Clone)]
pub enum Request {
    Archive(Vec<String>),
    Unarchive(Vec<String>),
    Delete(Vec<String>),
    /// Every session of the project, without its memory.
    DeleteProject(PathBuf),
    Purge {
        selection: Selection,
        picker: bool,
    },
    Retry(Arc<RemainingBatch>),
    #[cfg(target_os = "linux")]
    RemoveEmpty(Vec<PathBuf>),
    CleanOrphans(Vec<String>),
}

impl Request {
    fn project_review(&self) -> bool {
        matches!(self, Self::Purge { .. } | Self::Retry(_))
    }

    fn deletes(&self) -> bool {
        !matches!(self, Self::Archive(_) | Self::Unarchive(_))
    }
}

/// A plan with what is needed to show it.
struct Preview {
    plan: Plan,
    names: HashMap<String, String>,
    /// The last activity of each session, if it is known.
    active: HashMap<String, SystemTime>,
    /// How many sessions and subagents each project has, by its `project`.
    totals: HashMap<String, usize>,
    program: String,
    available_projects: Vec<(PathBuf, Vec<String>)>,
}

impl Preview {
    fn label(&self, id: &str) -> String {
        match self.names.get(id) {
            Some(name) => format!("{name} ({id})"),
            None => id.to_owned(),
        }
    }

    fn subject_label(&self, subject: &Subject) -> String {
        match subject.primary_id() {
            Some(id) => self.label(id),
            None => subject.to_string(),
        }
    }

    /// The name of the only item, or how many there are.
    fn short_label(&self, items: &[&Subject]) -> String {
        match items {
            [item] => match item.primary_id() {
                Some(id) => self.names.get(id).map_or(id, String::as_str).into(),
                None => item.to_string(),
            },
            _ if items.iter().all(|item| item.primary_id().is_some()) => {
                count_text(items.len(), "session")
            }
            _ => count_text(items.len(), "item"),
        }
    }

    fn sessions(&self) -> impl Iterator<Item = &PlannedSession> {
        self.plan.operations.iter().flat_map(|o| &o.sessions)
    }

    fn counts(&self) -> (usize, usize) {
        counts(self.sessions())
    }
}

/// The number of sessions with their side chats, and of subagents.
fn counts<'a>(sessions: impl Iterator<Item = &'a PlannedSession>) -> (usize, usize) {
    let (subagents, sessions): (Vec<_>, Vec<_>) =
        sessions.partition(|session| session.role == Role::Subagent);
    (sessions.len(), subagents.len())
}

/// The same for every spelling of the project of a session; empty if it is unknown.
fn project(path: Option<&Path>) -> String {
    path.map(key).unwrap_or_default()
}

/// Something that the user must accept, each on its own.
struct Accept {
    /// `None` for a large deletion, which only this window asks about.
    what: Option<Acknowledgement>,
    text: String,
    accepted: bool,
}

enum Step {
    Progress(Vec<ItemResult>),
    Finished(Vec<ItemResult>, Option<Arc<RemainingBatch>>),
}

enum Stage {
    Planning(Receiver<(Cache, Preview)>),
    Confirm(Preview, Vec<Accept>),
    Running {
        preview: Preview,
        steps: Receiver<Step>,
        results: Vec<ItemResult>,
        stop: Arc<AtomicBool>,
        started: Instant,
        /// How long the rest will take, once enough items are done to say it.
        left: Option<String>,
    },
    Done {
        results: Vec<ItemResult>,
        remaining: Option<Arc<RemainingBatch>>,
        /// The lines of the header, the title first.
        header: Vec<String>,
        /// Everything that is shown, for the clipboard.
        copy: String,
    },
    /// The planning thread ended without a plan.
    Broken,
}

/// How the user leaves an action.
pub enum Exit {
    Back,
    /// The same request again, with a new plan.
    Again(Request),
}

pub enum Event {
    Planned(Cache),
    /// The storage has changed.
    Finished,
}

pub struct Action {
    world: Arc<World>,
    provider: Provider,
    request: Request,
    stage: Stage,
    /// What must be seen without opening the details, each in one line.
    short: Lines,
    /// The details, which are closed at first.
    lines: Lines,
    pub(super) open: bool,
    /// The height of what is below the part that scrolls.
    pinned: f32,
    /// What planning has read, for the run.
    cache: Cache,
    /// The user closed the window during the run.
    closing: bool,
    /// Why the confirmed plan did not start.
    refused: Option<String>,
    /// The user wants a new plan instead of one that can do nothing.
    next: Option<Request>,
    reviewing: bool,
    /// When the plan arrived, and from when it can be confirmed, in egui's time.
    planned: f64,
    confirm_from: Option<f64>,
}

impl Action {
    pub fn plan(
        world: &Arc<World>,
        provider: Provider,
        request: Request,
        mut cache: Cache,
        ctx: &egui::Context,
    ) -> Self {
        let (sender, receiver) = channel();
        let action = Self {
            world: world.clone(),
            provider,
            request: request.clone(),
            stage: Stage::Planning(receiver),
            short: Lines::default(),
            lines: Lines::default(),
            open: false,
            pinned: 0.0,
            cache: Cache::default(),
            closing: false,
            refused: None,
            next: None,
            reviewing: matches!(request, Request::Purge { .. }),
            planned: 0.0,
            confirm_from: None,
        };
        forget_focus(ctx);
        let (world, ctx) = (world.clone(), ctx.clone());
        thread::spawn(move || {
            let preview = prepare(&world, provider, &request, &mut cache);
            let _ = sender.send((cache, preview));
            ctx.request_repaint();
        });
        action
    }

    /// Takes what the thread has done, and keeps the window open while something runs.
    pub fn tick(&mut self, ctx: &egui::Context) -> Option<Event> {
        let event = self.receive(ctx);
        if ctx.input(|input| input.viewport().close_requested())
            && let Stage::Running { stop, .. } = &self.stage
        {
            stop.store(true, Relaxed);
            self.closing = true;
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        }
        event
    }

    fn receive(&mut self, ctx: &egui::Context) -> Option<Event> {
        match &mut self.stage {
            Stage::Planning(receiver) => match receiver.try_recv() {
                Ok((cache, preview)) => {
                    forget_focus(ctx);
                    self.lines = Lines::new(describe(&self.request, &preview));
                    // If nothing can be done, the reasons are all there is to show.
                    self.open = preview.plan.operations.is_empty();
                    self.short = Lines::new(if self.open {
                        Vec::new()
                    } else {
                        left_out_short(&preview).collect()
                    });
                    let accepts = accepts(&self.request, &preview);
                    self.stage = Stage::Confirm(preview, accepts);
                    self.planned = ctx.input(|input| input.time);
                    self.cache = cache.clone();
                    Some(Event::Planned(cache))
                }
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    self.stage = Stage::Broken;
                    None
                }
            },
            Stage::Running {
                preview,
                steps,
                results,
                started,
                left,
                ..
            } => {
                let mut finished = false;
                let mut remaining = None;
                loop {
                    match steps.try_recv() {
                        Ok(Step::Progress(now)) => {
                            *results = now;
                            let all = preview.plan.operations.len();
                            *left = time_left(started.elapsed(), results.len(), all);
                            self.short = Lines::new(problems(preview, results));
                            self.lines = Lines::new(progress(preview, results));
                        }
                        Ok(Step::Finished(all, rest)) => {
                            remaining = rest;
                            *results = all;
                            finished = true;
                            break;
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            // The thread died, so nothing is certain about the rest.
                            let rest = &preview.plan.operations[results.len()..];
                            results.extend(rest.iter().map(|operation| {
                                ItemResult {
                                    subject: operation.subject.clone(),
                                    status: Status::Unknown,
                                    reason:
                                        "KLeaner stopped unexpectedly before this item was checked"
                                            .into(),
                                    leftovers: Vec::new(),
                                    before: None,
                                    after: None,
                                }
                            }));
                            finished = true;
                            break;
                        }
                    }
                }
                if !finished {
                    return None;
                }
                forget_focus(ctx);
                self.open = false;
                let mut short = problems(preview, results);
                if !lists_blocked(preview, results) {
                    short.extend(left_out_short(preview));
                }
                self.short = Lines::new(short);
                self.lines = Lines::new(outcome(&self.request, preview, results, true));
                let results = std::mem::take(results);
                // What went wrong stays on the screen, also if the user wanted to leave.
                let expected = |r: &ItemResult| is_clean(r) || r.status == Status::Skipped;
                if self.closing && results.iter().all(expected) {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                let confirmed = question(&self.request, preview);
                let header =
                    result_header(self.provider, &self.request, &confirmed, preview, &results);
                let copied = outcome(&self.request, preview, &results, false);
                let lines = copied.into_iter().map(|line| match line.style {
                    Style::Text => format!("  {}", line.text),
                    _ => line.text,
                });
                let copy: Vec<_> = header.iter().cloned().chain(lines).collect();
                self.stage = Stage::Done {
                    results,
                    remaining,
                    header,
                    copy: copy.join("\n"),
                };
                Some(Event::Finished)
            }
            _ => None,
        }
    }

    /// Runs the plan that is on the screen, if everything was accepted.
    fn run(&mut self, ctx: &egui::Context) {
        let Stage::Confirm(preview, accepts) = &self.stage else {
            return;
        };
        if !accepts.iter().all(|accept| accept.accepted) {
            return;
        }
        let accepted: Vec<_> = accepts.iter().filter_map(|accept| accept.what).collect();
        let large = accepts
            .iter()
            .any(|accept| accept.what.is_none() && accept.accepted);
        let Some(plan) = preview.plan.confirm_batch(&accepted, large) else {
            return;
        };
        // Refuse to start while an update holds the exclusive lock.
        let lock = match (self.world.lock)() {
            Ok(lock) => lock,
            Err(reason) => {
                self.refused = Some(reason);
                return;
            }
        };
        let (sender, steps) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (world, provider) = (self.world.clone(), self.provider);
        let (thread_stop, thread_ctx) = (stop.clone(), ctx.clone());
        let cache = std::mem::take(&mut self.cache);
        thread::spawn(move || {
            let _lock = lock;
            let access = Access {
                env: &*world.env,
                processes: &world.processes,
                find: &|| (world.find)(provider, &world.folder),
                folder: &world.folder,
                timeout: TIMEOUT,
                proceed: &|results| {
                    let _ = sender.send(Step::Progress(results.to_vec()));
                    thread_ctx.request_repaint();
                    !thread_stop.load(Relaxed)
                },
            };
            let (results, remaining) = if plan.batch.is_some() {
                let outcome = execute::execute_batch(plan, &access, cache);
                (outcome.results, outcome.remaining)
            } else {
                (execute::execute(plan, &access, cache), None)
            };
            let _ = sender.send(Step::Finished(results, remaining.map(Arc::new)));
            thread_ctx.request_repaint();
        });
        forget_focus(ctx);
        self.open = false;
        self.short = Lines::default();
        self.lines = Lines::new(progress(preview, &[]));
        let Stage::Confirm(preview, _) = std::mem::replace(&mut self.stage, Stage::Broken) else {
            unreachable!();
        };
        self.stage = Stage::Running {
            preview,
            steps,
            results: Vec::new(),
            stop,
            started: Instant::now(),
            left: None,
        };
    }

    /// Fills the window until the user leaves. `selected` is how many sessions of the list are
    /// selected, if the list is up to date.
    pub fn show(&mut self, ui: &mut Ui, selected: Option<usize>) -> Option<Exit> {
        // Each stage has its own IDs, so that a key press meant for one never reaches the next.
        let stage = match &self.stage {
            Stage::Planning(_) | Stage::Broken => "action-planning",
            Stage::Confirm(..) if self.reviewing => "action-review",
            Stage::Confirm(..) => "action-confirm",
            Stage::Running { .. } => "action-running",
            Stage::Done { .. } => "action-done",
        };
        let (mut leave, mut run) = (false, false);
        let window = ui.ctx().content_rect().size();
        let modal = egui::Modal::new(Id::unique(stage))
            // There is nothing behind it to dim.
            .backdrop_color(Color32::TRANSPARENT)
            .frame(egui::Frame::popup(ui.style()).inner_margin(0));
        modal.show(ui.ctx(), |ui| {
            ui.set_width(WIDTH.min(window.x - 4.0 * theme::S4) + 2.0 * theme::S4);
            ui.spacing_mut().item_spacing.y = 0.0;
            let part = |top, bottom| {
                egui::Frame::new().inner_margin(egui::Margin {
                    left: theme::M4,
                    right: theme::M4,
                    top,
                    bottom,
                })
            };
            // The title, the question and the buttons always stay in the window. The rest scrolls.
            let start = ui.min_rect().top();
            part(theme::M3, theme::M2).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = theme::S1;
                self.head(ui);
            });
            let head = ui.min_rect().bottom() - start;
            let room = (window.y - 2.0 * theme::S4 - self.pinned).max(0.0);
            part(0, 0).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = theme::S2;
                egui::ScrollArea::vertical()
                    .id_salt(stage)
                    .auto_shrink([false, true])
                    // Otherwise it does not grow with its content.
                    .min_scrolled_height(room)
                    .max_height(room)
                    .show(ui, |ui| {
                        widgets::scroll_keys(ui);
                        // Room for the scroll bar.
                        ui.set_max_width(ui.available_width() - theme::S3);
                        self.content(ui, selected);
                    });
            });
            let top = ui.min_rect().bottom();
            ui.add_space(theme::S2);
            let foot = part(theme::M2, theme::M3).fill(theme::BACKDROP_TOP);
            foot.show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = theme::S2;
                (leave, run) = self.buttons(ui, selected.is_some());
            });
            let pinned = head + ui.min_rect().bottom() - top;
            if self.pinned != pinned {
                self.pinned = pinned;
                ui.ctx().request_repaint();
            }
        });
        if run {
            self.run(ui.ctx());
        }
        let running = matches!(self.stage, Stage::Running { .. });
        if let Some(request) = self.next.take() {
            return Some(Exit::Again(request));
        }
        let mut escape = ui.input(|input| input.key_pressed(Key::Escape));
        // The first one only closes the details, if they can be closed.
        if escape && self.open && !self.nothing_to_do() {
            self.open = false;
            escape = false;
        }
        (!running && (leave || escape)).then_some(Exit::Back)
    }

    fn nothing_to_do(&self) -> bool {
        matches!(&self.stage, Stage::Confirm(preview, _) if preview.plan.operations.is_empty())
    }

    /// The title, and the question of a confirmation.
    fn head(&self, ui: &mut Ui) {
        let (icon, color) = match self.request {
            _ if self.request.project_review() => (icons::ALERT, theme::DANGER),
            _ if self.request.deletes() => (icons::TRASH, theme::DANGER),
            _ => (icons::INBOX, theme::ACCENT),
        };
        // Red is only for the confirmation.
        let quiet = theme::TEXT_SECONDARY;
        let mut sure = None;
        let (icon, color, text) = match &self.stage {
            Stage::Planning(_) => (icon, quiet, "Making the plan".into()),
            Stage::Broken => (icons::ALERT, theme::INTERRUPTED, "There is no plan".into()),
            Stage::Confirm(..) if self.reviewing => {
                (icon, quiet, "Review Claude project data".into())
            }
            Stage::Confirm(preview, _) if preview.plan.operations.is_empty() => {
                let done = match self.request {
                    Request::Archive(_) => "archived",
                    Request::Unarchive(_) => "unarchived",
                    _ if self.request.project_review() => "removed",
                    _ => "deleted",
                };
                let text = format!("Nothing can be {done}");
                (icons::ALERT, theme::WAITING, text)
            }
            Stage::Confirm(preview, _) => {
                sure = Some(if self.request.deletes() {
                    "Are you sure? This cannot be undone."
                } else {
                    "Nothing is deleted."
                });
                (icon, color, question(&self.request, preview))
            }
            Stage::Running {
                preview, results, ..
            } => {
                let all = preview.plan.operations.len();
                let at = results.len().min(all - 1);
                let text = format!("Working on item {} of {all}", at + 1);
                (icon, quiet, text)
            }
            Stage::Done {
                results, header, ..
            } => {
                debug_assert_eq!(
                    header[0] == ALL_DONE,
                    !results.is_empty() && results.iter().all(is_clean)
                );
                let (icon, color) = match header[0].as_str() {
                    ALL_DONE => (icons::CHECK, theme::RUNNING),
                    NOTHING_DONE => (icons::X, theme::FAILED),
                    _ => (icons::ALERT, theme::WAITING),
                };
                (icon, color, header[0].clone())
            }
        };
        ui.horizontal(|ui| {
            widgets::icon(ui, icon, theme::DISPLAY, color);
            let text = RichText::new(text).font(fonts::semibold(theme::DISPLAY));
            ui.add(egui::Label::new(text.color(theme::TEXT_PRIMARY)).wrap());
        });
        if let Some(sure) = sure {
            ui.label(large(sure));
        }
    }

    /// What is between the title and the buttons.
    fn content(&mut self, ui: &mut Ui, selected: Option<usize>) {
        // What the details are called, if they can be closed.
        let mut toggle = Some("Details");
        let mut warnings = 0;
        match &self.stage {
            Stage::Planning(_) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Checking the current storage before review.");
                });
                return;
            }
            Stage::Broken => {
                widgets::wrapped(
                    ui,
                    "Planning stopped unexpectedly. Go back and check again.",
                );
                return;
            }
            Stage::Confirm(preview, _) if self.reviewing => {
                let Request::Purge { selection, picker } = &self.request else {
                    unreachable!();
                };
                self.next = review(ui, preview, selection, *picker);
                toggle = Some("What will happen?");
                warnings = preview.plan.warnings.len() + preview.plan.notes.len();
            }
            Stage::Confirm(preview, _) if preview.plan.operations.is_empty() => {
                widgets::wrapped(ui, &summary(&self.request, preview));
                toggle = None;
            }
            Stage::Confirm(preview, _) => {
                egui::Frame::new()
                    .fill(theme::BACKDROP_TOP)
                    .corner_radius(theme::R_MD)
                    .inner_margin(theme::S2)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        widgets::wrapped(ui, &summary(&self.request, preview));
                    });
                toggle = Some("What will happen?");
                warnings = preview.plan.warnings.len() + preview.plan.notes.len();
            }
            Stage::Running {
                preview,
                results,
                stop,
                left,
                ..
            } => {
                let operations = &preview.plan.operations;
                let at = results.len().min(operations.len() - 1);
                // The list's "Working" line can be scrolled out of view.
                let item = preview.subject_label(&operations[at].subject);
                ui.add(egui::Label::new(super::view::one_line(&item)).truncate());
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(if self.closing {
                        "The window closes after the current item."
                    } else if stop.load(Relaxed) {
                        "Stopping after the current item."
                    } else {
                        left.as_deref().unwrap_or(TAKES_TIME)
                    });
                });
                let done = results.len() as f32 / operations.len() as f32;
                let bar = egui::ProgressBar::new(done).fill(theme::ACCENT);
                let bar = ui.add(bar.desired_height(6.0));
                ui.ctx()
                    .accesskit_node_builder(bar.id, |node| node.set_label("Progress"));
            }
            Stage::Done {
                header,
                results,
                remaining,
                ..
            } => {
                if results.iter().any(needs_attention) && remaining.is_none() {
                    widgets::wrapped(
                        ui,
                        "Open Details for each result. Return to the list to review any sessions still present or open Leftover data for eligible records.",
                    );
                }
                for text in &header[2..] {
                    ui.add(egui::Label::new(large(text)).wrap());
                }
                let confirmed = RichText::new(&header[1]).color(theme::TEXT_SECONDARY);
                ui.add(egui::Label::new(confirmed).wrap());
                if let Some(selected @ 1..) = selected {
                    let are = if selected == 1 { "is" } else { "are" };
                    let sessions = count_text(selected, "session");
                    ui.label(format!("{sessions} {are} still selected."));
                }
            }
        }
        self.short.show(ui);
        if let Some(text) = toggle {
            let icon = if self.open {
                icons::CHEVRON_DOWN
            } else {
                icons::CHEVRON_RIGHT
            };
            let button = ui.horizontal(|ui| {
                let button = widgets::button(ui, Some(icon), text);
                if warnings > 0 {
                    widgets::icon(ui, icons::ALERT, theme::BODY, theme::WAITING);
                    let text = RichText::new(count_text(warnings, "warning"));
                    ui.label(text.color(theme::WAITING));
                }
                button
            });
            let button = button.inner;
            if button.clicked() {
                self.open = !self.open;
                if self.open {
                    // In a low window the details would open out of view.
                    button.scroll_to_me(Some(egui::Align::TOP));
                }
            }
            ui.ctx()
                .accesskit_node_builder(button.id, |node| node.set_expanded(self.open));
        }
        if self.open {
            self.lines.show(ui);
        } else if !self.reviewing
            && let Stage::Confirm(preview, _) = &self.stage
        {
            for operation in &preview.plan.operations {
                if !matches!(operation.method, Method::Purge { .. }) {
                    continue;
                }
                ui.label(preview.subject_label(&operation.subject));
                for effect in &operation.shared_changes {
                    if matches!(effect, SharedEffect::ClaudeProjectSettings { .. }) {
                        widgets::wrapped(ui, &effect.to_string());
                    }
                }
                if let MemoryEffect::Remove(memory) | MemoryEffect::RemoveEmpty(memory) =
                    &operation.memory
                {
                    widgets::wrapped(ui, &operation.memory.to_string());
                    if matches!(&operation.memory, MemoryEffect::Remove(_)) {
                        problem(ui, theme::WAITING, plan::PURGE_MEMORY_WARNING);
                    }
                    for file in &operation.files {
                        if file.file.path.starts_with(memory) {
                            widgets::wrapped(ui, &path_text(&file.file.path));
                        }
                    }
                }
            }
        }
    }

    /// Whether the user leaves, and whether the plan is confirmed.
    fn buttons(&mut self, ui: &mut Ui, scan_done: bool) -> (bool, bool) {
        let question = match &self.stage {
            Stage::Confirm(preview, _) => question(&self.request, preview),
            _ => String::new(),
        };
        match &mut self.stage {
            Stage::Planning(_) => (cancel(ui), false),
            Stage::Broken => (
                widgets::large_button(ui, None, "Back", "Back").clicked(),
                false,
            ),
            Stage::Confirm(preview, _) if self.reviewing => {
                if preview.plan.operations.is_empty() {
                    widgets::wrapped(
                        ui,
                        "Choose an available scope above, or go back to adjust the selection.",
                    );
                }
                let buttons = ui.horizontal_wrapped(|ui| {
                    let back = cancel(ui);
                    if widgets::button(ui, Some(icons::REFRESH), "Check again").clicked() {
                        self.next = Some(self.request.clone());
                    }
                    if !preview.plan.operations.is_empty()
                        && widgets::primary_button(ui, None, "Continue to confirmation").clicked()
                    {
                        self.reviewing = false;
                        self.open = false;
                        self.planned = ui.input(|input| input.time);
                        self.confirm_from = None;
                        forget_focus(ui.ctx());
                    }
                    back
                });
                (buttons.inner, false)
            }
            Stage::Confirm(preview, _) if preview.plan.operations.is_empty() => {
                let back = ui.horizontal(|ui| {
                    let back = widgets::large_button(ui, None, "Back", "Back").clicked();
                    let (icon, again) = (Some(icons::REFRESH), "Check again");
                    if widgets::large_button(ui, icon, again, again).clicked() {
                        self.next = Some(self.request.clone());
                    }
                    back
                });
                (back.inner, false)
            }
            Stage::Done {
                copy, remaining, ..
            } => {
                let back = ui.horizontal_wrapped(|ui| {
                    let text = "Back to sessions";
                    let back = widgets::large_button(ui, None, text, text).clicked();
                    if remaining.is_some() && !scan_done {
                        ui.label("Retry available after the scan.");
                    }
                    if let Some(remaining) = remaining
                        && scan_done
                        && widgets::button(ui, Some(icons::REFRESH), "Retry remaining").clicked()
                    {
                        self.next = Some(Request::Retry(remaining.clone()));
                    }
                    widgets::copy_button(ui, "copy-results", "Copy results", copy);
                    back
                });
                (back.inner, false)
            }
            Stage::Running { stop, .. } => {
                if !stop.load(Relaxed) {
                    let text = "Stop after this item";
                    if widgets::large_button(ui, None, text, text).clicked() {
                        stop.store(true, Relaxed);
                    }
                }
                (false, false)
            }
            Stage::Confirm(preview, accepts) => {
                // Close together, so that "What will happen?" is in view in the smallest window.
                let spacing = ui.spacing_mut();
                spacing.interact_size.y = 24.0;
                spacing.item_spacing.y = 2.0;
                if self.request.project_review() {
                    widgets::wrapped(
                        ui,
                        "Only the reviewed project and session effects will be attempted. Open What will happen? for the scope.",
                    );
                } else if self.request.deletes() && preview.sessions().next().is_some() {
                    widgets::wrapped(
                        ui,
                        if self.provider == Provider::Claude {
                            "Delete keeps project memory and the settings entry. An exact last-session pointer can be cleared."
                        } else {
                            "Codex may keep memories made from these sessions."
                        },
                    );
                }
                if let Some(reason) = &self.refused {
                    problem(ui, theme::WAITING, reason);
                }
                for accept in accepts.iter_mut() {
                    widgets::checkbox(ui, &mut accept.accepted, &accept.text);
                }
                ui.add_space(theme::S1);
                let now = ui.input(|input| input.time);
                // Not from the first frame: it can be slow, and clicks during it arrive after it.
                if self.confirm_from.is_none() && now > self.planned {
                    self.confirm_from = Some(now + CONFIRM_DELAY);
                }
                let wait = self.confirm_from.map_or(CONFIRM_DELAY, |from| from - now);
                if self.confirm_from.is_none() {
                    ui.ctx().request_repaint();
                } else if wait > 0.0 {
                    let wait = Duration::from_secs_f64(wait);
                    ui.ctx().request_repaint_after(wait);
                }
                let ready = wait <= 0.0 && accepts.iter().all(|accept| accept.accepted);
                let deletes = self.request.deletes();
                if !ready {
                    widgets::wrapped(
                        ui,
                        if wait > 0.0 {
                            "Confirmation will be ready in a moment."
                        } else {
                            "Tick the acknowledgements above to continue."
                        },
                    );
                }
                egui::Sides::new().show(ui, cancel, |ui| {
                    ui.add_enabled_ui(ready, |ui| {
                        // The title has the whole question, which can be long.
                        let (icon, text) = match self.request {
                            Request::Archive(_) => (icons::INBOX, "Archive"),
                            Request::Unarchive(_) => (icons::INBOX, "Unarchive"),
                            _ if self.request.project_review() => {
                                (icons::ALERT, project_verb(preview))
                            }
                            Request::CleanOrphans(_) => (icons::TRASH, "Remove orphan records"),
                            #[cfg(target_os = "linux")]
                            Request::RemoveEmpty(_) => (icons::TRASH, "Remove empty folders"),
                            _ => (icons::TRASH, "Permanently delete"),
                        };
                        if deletes {
                            widgets::large_danger_button(ui, Some(icon), text, &question)
                        } else {
                            widgets::large_primary_button(ui, Some(icon), text, &question)
                        }
                        .clicked()
                    })
                    .inner
                })
            }
        }
    }
}

fn cancel(ui: &mut Ui) -> bool {
    widgets::large_button(ui, None, "Cancel", "Cancel").clicked()
}

fn large(text: &str) -> RichText {
    RichText::new(text)
        .size(theme::LARGE)
        .color(theme::TEXT_PRIMARY)
}

/// The action in words, for the title, the button and the results.
fn question(request: &Request, preview: &Preview) -> String {
    let project = |path: &PathBuf| {
        let name = path.file_name().unwrap_or(path.as_os_str());
        super::view::one_line(&name.to_string_lossy())
    };
    // Not operations: a session and its side chat are one operation.
    let sessions = count_text(preview.counts().0, "session");
    match request {
        Request::Archive(_) => format!("Archive {sessions}"),
        Request::Unarchive(_) => format!("Unarchive {sessions}"),
        Request::Delete(_) => format!("Permanently delete {sessions}"),
        Request::DeleteProject(path) => {
            format!("Permanently delete {sessions} of {}", project(path))
        }
        Request::Purge { .. } | Request::Retry(_) => {
            format!(
                "{} · {}",
                project_verb(preview),
                count_text(preview.plan.operations.len(), "item")
            )
        }
        Request::CleanOrphans(_) => format!(
            "Clean orphan records for {}",
            count_text(preview.plan.operations.len(), "ID")
        ),
        #[cfg(target_os = "linux")]
        Request::RemoveEmpty(_) => format!(
            "Remove {}",
            count_text(preview.plan.operations.len(), "empty folder")
        ),
    }
}

fn project_verb(preview: &Preview) -> &'static str {
    let operations = &preview.plan.operations;
    if operations
        .iter()
        .all(|op| matches!(op.method, Method::Purge { .. }))
    {
        "Purge project data"
    } else {
        "Delete verified items"
    }
}

fn review(ui: &mut Ui, preview: &Preview, selection: &Selection, picker: bool) -> Option<Request> {
    let mut next = None;
    widgets::wrapped(
        ui,
        "Purge covers whole Claude projects and can remove private memory, prompts and project settings. Review what stays before confirming.",
    );
    let batch = preview.plan.batch.as_ref()?;
    if !picker && selection.selected.is_empty() {
        widgets::wrapped(ui, "This review uses the project opened in Details.");
    }
    let projects = batch
        .projects
        .iter()
        .filter(|row| row.choice != Choice::Omit)
        .count();
    if projects > 0 {
        ui.label(format!(
            "{} in review · {} originally selected",
            count_text(projects, "project"),
            count_text(selection.selected.len(), "session")
        ));
    }
    if batch.projects.is_empty() && preview.available_projects.is_empty() {
        widgets::wrapped(
            ui,
            "There are no known project paths to purge. Use Delete for eligible sessions or open Leftover data.",
        );
    }
    if !selection.selected.is_empty()
        && widgets::button(ui, Some(icons::TRASH), "Delete selected instead").clicked()
    {
        next = Some(Request::Delete(selection.selected.clone()));
    }
    let mut change = |path: &Path, choice| {
        let mut selection = selection.clone();
        selection.projects.insert(path.to_path_buf(), choice);
        next = Some(Request::Purge { selection, picker });
    };
    if picker {
        widgets::section_heading(ui, "Choose projects");
        for (path, members) in &preview.available_projects {
            if batch
                .projects
                .iter()
                .any(|row| row.path == *path && row.choice != Choice::Omit)
            {
                continue;
            }
            let label = format!(
                "Review {} · {}",
                path_text(path),
                count_text(members.len(), "session")
            );
            if ui.button(label).clicked() {
                change(path, Choice::Purge(Whole::IncludeAll(members.clone())));
            }
        }
    }
    if !picker {
        for row in batch
            .projects
            .iter()
            .filter(|row| row.choice == Choice::Omit)
        {
            let label = format!("Review {} again", path_text(&row.path));
            if ui.button(label).clicked() {
                change(&row.path, Choice::Purge(Whole::Selected));
            }
        }
    }
    for row in batch
        .projects
        .iter()
        .filter(|row| row.choice != Choice::Omit)
    {
        ui.separator();
        widgets::section_heading(ui, &path_text(&row.path));
        let latest = row.latest.map_or("unknown".into(), |time| {
            format!("{} UTC", date_text(Some(time)))
        });
        widgets::wrapped(
            ui,
            &format!(
                "{} of {} sessions selected · {} hidden by filters · {} additional · {} dependent · {} · latest {latest}",
                row.selected.len(),
                row.total.len(),
                row.hidden.len(),
                row.additional.len(),
                row.dependencies.len(),
                size_text(row.bytes),
            ),
        );
        for storage in &row.storage {
            widgets::wrapped(ui, &format!("Storage folder · {}", path_text(storage)));
        }
        let show_members = |ui: &mut Ui, heading, ids: &[String]| {
            if !ids.is_empty() {
                ui.collapsing(heading, |ui| {
                    for id in ids {
                        widgets::wrapped(ui, &preview.label(id));
                    }
                });
            }
        };
        ui.push_id(&row.path, |ui| {
            show_members(ui, "Show hidden sessions", &row.hidden);
            show_members(ui, "Show additional sessions", &row.additional);
            show_members(ui, "Show dependent sessions", &row.dependencies);
            for reason in &row.reasons {
                problem(ui, theme::WAITING, &reason.detail);
            }
            if matches!(row.choice, Choice::Verified(_)) {
                for reason in &row.native_blocks {
                    widgets::wrapped(ui, &format!("Native purge unavailable · {}", reason.detail));
                }
            }
            let scope = match row.choice {
                Choice::DeleteSelected => "Delete selected sessions in this project",
                Choice::Verified(_) => "Delete verified items",
                Choice::Purge(_) if row.whole() => "Whole project review",
                _ => "Waiting for whole-project selection",
            };
            widgets::wrapped(ui, scope);
            if let Some(count) = row.prompt_count {
                ui.label(format!("{} in scope", count_text(count, "prompt record")));
            } else {
                ui.label("Prompt count unavailable");
            }
            if row.operations.is_empty() {
                ui.label("Memory and settings effects await an eligible scope.");
            } else {
                let operations = row
                    .operations
                    .iter()
                    .map(|&at| &preview.plan.operations[at]);
                let memory = operations
                    .clone()
                    .map(|op| match &op.memory {
                        MemoryEffect::Remove(path) => {
                            format!("Review removes memory at {}", path_text(path))
                        }
                        MemoryEffect::RemoveEmpty(path) => format!(
                            "Review removes the empty memory folder at {}",
                            path_text(path)
                        ),
                        MemoryEffect::Shared => "Shared project memory stays".into(),
                        MemoryEffect::Kept => "Project memory stays".into(),
                        MemoryEffect::ProviderManaged => "Memory remains provider-managed".into(),
                        MemoryEffect::Unchanged => "Memory does not change".into(),
                    })
                    .collect::<std::collections::BTreeSet<_>>();
                for effect in memory {
                    widgets::wrapped(ui, &effect);
                }
                let settings = operations
                    .flat_map(|op| &op.shared_changes)
                    .any(|effect| matches!(effect, SharedEffect::ClaudeProjectSettings { .. }));
                ui.label(if settings {
                    "Review removes the listed project settings."
                } else {
                    "The project settings entry is outside this scope."
                });
            }
            ui.horizontal_wrapped(|ui| {
                if !row.whole() {
                    let label = format!("Include all {} sessions", row.total.len());
                    if widgets::button(ui, None, &label).clicked() {
                        change(
                            &row.path,
                            Choice::Purge(Whole::IncludeAll(row.total.clone())),
                        );
                    }
                } else if matches!(row.choice, Choice::Purge(_)) && row.operations.is_empty() {
                    if widgets::button(ui, None, "Review verified items").clicked() {
                        change(
                            &row.path,
                            Choice::Verified(Whole::IncludeAll(row.total.clone())),
                        );
                    }
                } else if matches!(row.choice, Choice::Verified(_))
                    && widgets::button(ui, None, "Review native purge again").clicked()
                {
                    change(
                        &row.path,
                        Choice::Purge(Whole::IncludeAll(row.total.clone())),
                    );
                }
                if !row.selected.is_empty()
                    && row.choice != Choice::DeleteSelected
                    && widgets::button(ui, None, "Delete selected in this project").clicked()
                {
                    change(&row.path, Choice::DeleteSelected);
                }
                if widgets::ghost_button(ui, None, "Leave project out").clicked() {
                    change(&row.path, Choice::Omit);
                }
            });
        });
    }
    next
}

/// Without this, Enter could press a button that appears where the focus was.
fn forget_focus(ctx: &egui::Context) {
    ctx.memory_mut(|memory| {
        if let Some(id) = memory.focused() {
            memory.surrender_focus(id);
        }
    });
}

/// Reads the storage again and plans. It changes nothing.
fn prepare(world: &World, provider: Provider, request: &Request, cache: &mut Cache) -> Preview {
    let find = || (world.find)(provider, &world.folder);
    let access = Access {
        env: &*world.env,
        processes: &world.processes,
        find: &find,
        folder: &world.folder,
        timeout: TIMEOUT,
        proceed: &|_| false,
    };
    let reviewed = match request {
        Request::Purge { selection, .. } => Some(execute::preview_batch(selection, &access)),
        Request::Retry(remaining) => Some(remaining.preview(&access)),
        _ => None,
    };
    let data = inventory::collect_one(&*world.env, provider, cache, world.processes);
    #[cfg(target_os = "linux")]
    let direct_storage = matches!(request, Request::RemoveEmpty(_));
    #[cfg(windows)]
    let direct_storage = false;
    let program = (reviewed.is_none() && !direct_storage).then(find);
    let version = program
        .as_ref()
        .and_then(|result| result.as_ref().ok())
        .and_then(|program| program.version);
    let plan = reviewed.unwrap_or_else(|| {
        let request = match request {
            Request::Archive(ids) => plan::Request::Archive(ids),
            Request::Unarchive(ids) => plan::Request::Unarchive(ids),
            Request::Delete(ids) => plan::Request::Delete(ids),
            Request::DeleteProject(path) => plan::Request::DeleteProject(path),
            Request::CleanOrphans(ids) => plan::Request::CleanOrphans(ids),
            #[cfg(target_os = "linux")]
            Request::RemoveEmpty(paths) => plan::Request::PruneStorage(paths),
            Request::Purge { .. } | Request::Retry(_) => unreachable!(),
        };
        plan::plan(&data, version, &request, &check_paths)
    });
    let mut available_projects = Vec::new();
    if matches!(request, Request::Purge { picker: true, .. }) {
        let graph = plan::Graph::new(&data);
        for project in data.projects.iter().chain(&data.without_sessions) {
            if let Some(path) = &project.path {
                let members = project
                    .sessions
                    .iter()
                    .filter(|session| !graph.is_subagent(&session.id))
                    .map(|session| session.id.clone())
                    .collect();
                available_projects.push((path.clone(), members));
            }
        }
    }
    let sessions = || data.projects.iter().flat_map(|project| &project.sessions);
    let mut totals = HashMap::new();
    for session in sessions() {
        *totals.entry(project(session.cwd.as_deref())).or_default() += 1;
    }
    let active = |s: &Session| Some((s.id.clone(), s.last_activity()?));
    let plan_program = plan
        .batch
        .as_ref()
        .and_then(|batch| Some((batch.program.clone()?, batch.version)));
    Preview {
        plan,
        names: sessions()
            .map(|s| (s.id.clone(), session_name(s)))
            .collect(),
        active: sessions().filter_map(active).collect(),
        totals,
        available_projects,
        program: if direct_storage {
            "KLeaner checks and removes only the listed empty directories.".into()
        } else {
            program_text(provider, program, plan_program)
        },
    }
}

fn program_text(
    provider: Provider,
    program: Option<std::io::Result<crate::run::Program>>,
    reviewed: Option<(PathBuf, Option<plan::Version>)>,
) -> String {
    let (path, version) = match (reviewed, program) {
        (Some(reviewed), _) => reviewed,
        (_, Some(Ok(program))) => (program.path, program.version),
        (_, Some(Err(error))) => return format!("{} was not found: {error}", name(provider)),
        _ => return format!("{} could not be verified for this review", name(provider)),
    };
    let version = version.map_or("with an unknown version".into(), |version| {
        version.to_string()
    });
    format!("{} {version} · {}", name(provider), path_text(&path))
}

fn accepts(request: &Request, preview: &Preview) -> Vec<Accept> {
    let plan = &preview.plan;
    if plan.operations.is_empty() {
        return Vec::new();
    }
    let mut accepts: Vec<_> = plan
        .acknowledgements
        .iter()
        .map(|&what| Accept {
            what: Some(what),
            text: match what {
                Acknowledgement::NewerVersion => format!(
                    "I accept a version of {} that KLeaner was not tested with.",
                    name(plan.provider)
                ),
                Acknowledgement::ProjectPurge => {
                    "I accept removal of the listed project settings, memory files, prompts and sessions."
                        .into()
                }
            },
            accepted: false,
        })
        .collect();
    let (sessions, subagents) = preview.counts();
    let count = sessions + subagents;
    if request.deletes()
        && (plan.large_batch() || count >= LARGE_COUNT || plan.reclaimed() >= LARGE_SIZE)
    {
        accepts.push(Accept {
            what: None,
            text: format!(
                "I accept this large deletion: {} with {}, {}.",
                count_text(sessions, "session"),
                count_text(subagents, "subagent"),
                size_text(plan.reclaimed())
            ),
            accepted: false,
        });
    }
    accepts
}

fn summary(request: &Request, preview: &Preview) -> String {
    let plan = &preview.plan;
    let provider = name(plan.provider);
    if plan.operations.is_empty() {
        return format!("{provider} · There is nothing to do. The reasons are below.");
    }
    let (sessions, subagents) = preview.counts();
    let mut parts = vec![provider.to_owned()];
    if sessions == 0 {
        if plan
            .operations
            .iter()
            .all(|o| matches!(o.subject, Subject::Project(_)))
        {
            parts.push("no sessions left".into());
        } else {
            parts.push(count_text(plan.operations.len(), "item"));
        }
    } else {
        let projects = preview.sessions().map(|s| project(s.project.as_deref()));
        let targets = plan.operations.iter().filter_map(|o| match &o.subject {
            Subject::Project(path) => Some(project(Some(path))),
            _ => None,
        });
        let projects = projects.chain(targets).collect::<HashSet<_>>().len();
        parts.push(count_text(projects, "project"));
        parts.push(count_text(sessions, "session"));
    }
    if subagents > 0 {
        parts.push(count_text(subagents, "subagent"));
    }
    if request.deletes() {
        parts.push(format!("{} (estimated)", size_text(plan.reclaimed())));
    }
    if !plan.blocked.is_empty() {
        parts.push(format!("{} left out", plan.blocked.len()));
    }
    parts.join(" · ")
}

/// The blocked items with the same reasons, together.
fn blocked(preview: &Preview) -> Vec<(&[BlockReason], Vec<&Subject>)> {
    let mut groups: Vec<(&[BlockReason], Vec<&Subject>)> = Vec::new();
    for blocked in &preview.plan.blocked {
        let same = groups.iter_mut().find(|(r, _)| *r == blocked.reasons);
        match same {
            Some((_, items)) => items.push(&blocked.subject),
            None => groups.push((&blocked.reasons, vec![&blocked.subject])),
        }
    }
    groups
}

fn left_out(lines: &mut Vec<Line>, preview: &Preview, show_names: bool) {
    let label = |item: &Subject| {
        if show_names {
            preview.subject_label(item)
        } else {
            item.to_string()
        }
    };
    if !preview.plan.blocked.is_empty() {
        lines.push(Line::heading("Left out, because it is blocked"));
    }
    for (reasons, items) in blocked(preview) {
        if let [item] = items.as_slice() {
            lines.push(Line::item(label(item)));
            lines.extend(reasons.iter().map(|reason| Line::text(&reason.detail)));
        } else {
            let count = preview.short_label(&items);
            lines.push(Line::item(format!("{count} for the same reason")));
            lines.extend(reasons.iter().map(|reason| Line::text(&reason.detail)));
            lines.extend(items.into_iter().map(|item| {
                let label = label(item);
                let kind = if item.primary_id().is_some() {
                    "Session"
                } else {
                    "Item"
                };
                Line::text(format!("{kind}: {label}"))
            }));
        }
    }
}

/// The results of a run have the blocked items as skipped ones, unless it died.
fn lists_blocked(preview: &Preview, results: &[ItemResult]) -> bool {
    results.len() > preview.plan.operations.len()
}

/// One line for each reason.
fn left_out_short(preview: &Preview) -> impl Iterator<Item = Line> {
    blocked(preview).into_iter().map(|(reasons, items)| {
        let what = preview.short_label(&items);
        let text = format!("Left out: {what} · {}", explain_blocks(reasons));
        Line::short(icons::ALERT, theme::WAITING, text)
    })
}

/// The whole plan. Nothing is shortened.
fn describe(request: &Request, preview: &Preview) -> Vec<Line> {
    let plan: &Contents = &preview.plan;
    let mut lines = Vec::new();
    let note = |text| Line::note(icons::INBOX, theme::TEXT_SECONDARY, text);
    match request {
        // Nothing will happen, so there is nothing to explain or to warn about.
        _ if plan.operations.is_empty() => {}
        Request::Archive(_) => lines.push(note(
            "Archiving is not deletion. The sessions stay on this computer, can be unarchived, and \
             usually use the same space.",
        )),
        Request::Unarchive(_) => lines.push(note(
            "The sessions move from Codex's archive back to its list. Nothing is deleted.",
        )),
        _ => {
            lines.push(Line::warning(
                "This cannot be undone, and KLeaner makes no backup. Copy what you want to keep to \
                 another folder first.",
            ));
            lines.push(Line::text(
                "Only data on this computer is deleted, not copies on the provider's servers or in \
                 your backups. If the server copies should go too, cancel and use \"Delete on \
                 server\" first. Project folders and their code are not touched.",
            ));
        }
    }
    if plan.operations.len() > 1 {
        lines.push(Line::text(TAKES_TIME));
    }
    lines.extend(plan.warnings.iter().map(Line::warning));
    let unseen = plan.notes.iter();
    lines.extend(unseen.map(|note| Line::warning(format!("Not everything was read: {note}"))));

    projects(&mut lines, request, preview);
    left_out(&mut lines, preview, true);
    let section = |lines: &mut Vec<Line>, title: &str, of: fn(&Operation) -> Vec<String>| {
        // Many sessions say the same.
        let mut seen = HashSet::new();
        let texts = plan.operations.iter().flat_map(of);
        let texts: Vec<_> = texts.filter(|text| seen.insert(text.clone())).collect();
        if !texts.is_empty() {
            lines.push(Line::heading(title));
            lines.extend(texts.iter().map(Line::text));
        }
    };
    // Before the sessions, which can be many.
    // For a deletion, it is beside the buttons.
    if !request.deletes() {
        section(&mut lines, "Memory", |o| vec![o.memory.to_string()]);
    }
    section(&mut lines, "Also changes", |o| {
        o.shared_changes.iter().map(ToString::to_string).collect()
    });
    // The memory files of a project without sessions are listed below.
    if preview.sessions().next().is_some() {
        lines.push(Line::heading(match request {
            Request::Archive(_) => "Will be archived",
            Request::Unarchive(_) => "Will be unarchived",
            _ => "Will be deleted",
        }));
    }
    for session in preview.sessions() {
        let role = match session.role {
            Role::Session => "Session",
            Role::Subagent => "Subagent",
            Role::SideChat => "Side chat",
        };
        lines.push(Line::item(preview.label(&session.id)));
        let project = session.project.as_deref();
        lines.push(Line::text(format!(
            "{role} · {} · project {}",
            size_text(session.size),
            project.map_or("unknown".into(), path_text)
        )));
    }
    section(&mut lines, "Can stay behind", |o| {
        o.exclusions.iter().map(ToString::to_string).collect()
    });
    section(&mut lines, "Is kept", |o| {
        o.kept
            .iter()
            .filter(|kept| {
                !o.deferred_results
                    .as_ref()
                    .is_some_and(|d| d.includes_folder(&kept.path))
            })
            .map(kept_text)
            .collect()
    });
    if !plan.operations.is_empty() {
        lines.push(Line::heading("Commands, files and folders"));
    }
    for operation in &plan.operations {
        lines.push(Line::item(preview.subject_label(&operation.subject)));
        match &operation.method {
            Method::CleanOrphan => lines.push(Line::text("Cleanup of the reviewed orphan records")),
            #[cfg(target_os = "linux")]
            Method::PruneStorage | Method::RestrictedMemory => {
                lines.push(Line::text("Remove only the reviewed storage entries"))
            }
            #[cfg(target_os = "linux")]
            Method::FinishReviewed => lines.push(Line::text(
                "Finish the reviewed cleanup for deleted sessions",
            )),
            Method::DeleteFiles => lines.push(Line::text(
                "KLeaner deletes these files, then these folders once they are empty:",
            )),
            Method::Run(commands) => lines.extend(
                commands
                    .iter()
                    .map(|command| Line::text(format!("Command: {}", command.join(" ")))),
            ),
            Method::Purge { command, .. } => {
                lines.push(Line::text(format!("Command: {}", command.join(" "))));
            }
        }
        for planned in &operation.files {
            let size = size_text(planned.file.size);
            let path = path_text(&planned.file.path);
            lines.push(Line::text(format!("File: {path} ({size})")));
        }
        let folders = operation.folders.iter();
        lines.extend(folders.map(|f| Line::text(format!("Folder: {}", path_text(&f.path)))));
        if let Some(deferred) = &operation.deferred_results {
            lines.extend(
                deferred
                    .files
                    .iter()
                    .map(|file| &file.file.path)
                    .chain(deferred.folders.iter().map(|folder| &folder.path))
                    .map(|path| {
                        Line::text(format!(
                            "After selected consumers are gone: {}",
                            path_text(path)
                        ))
                    }),
            );
        }
        #[cfg(target_os = "linux")]
        lines.extend(
            operation
                .claude_cleanup
                .iter()
                .map(|entry| Line::text(format!("Exact cleanup: {}", path_text(&entry.path)))),
        );
    }
    lines.push(Line::heading("Program"));
    lines.push(Line::text(&preview.program));
    lines
}

/// One line for each project, so that a session that was selected by mistake stands out.
fn projects(lines: &mut Vec<Line>, request: &Request, preview: &Preview) {
    let mut projects = BTreeMap::<String, (Option<&Path>, Vec<&PlannedSession>)>::new();
    for session in preview.sessions() {
        let path = session.project.as_deref();
        let (_, members) = projects.entry(project(path)).or_insert((path, Vec::new()));
        members.push(session);
    }
    for operation in &preview.plan.operations {
        if let Subject::Project(path) = &operation.subject {
            projects
                .entry(project(Some(path)))
                .or_insert((Some(path), Vec::new()));
        }
    }
    if projects.is_empty() {
        return;
    }
    let size = |sessions: &[&PlannedSession]| sessions.iter().map(|s| s.size).sum::<u64>();
    let mut projects: Vec<_> = projects.into_iter().collect();
    projects.sort_by_key(|(_, (_, sessions))| Reverse(size(sessions)));
    lines.push(Line::heading("Projects"));
    for (key, (path, sessions)) in projects {
        let label = path.map_or("Unknown project".into(), path_text);
        if sessions.is_empty() {
            lines.push(Line::item(label));
            continue;
        }
        let (count, subagents) = counts(sessions.iter().copied());
        let mut parts = vec![label, count_text(count, "session")];
        if subagents > 0 {
            parts.push(count_text(subagents, "subagent"));
        }
        let newest = sessions.iter().filter_map(|s| preview.active.get(&s.id));
        parts.push(size_text(size(&sessions)));
        parts.push(match newest.max() {
            Some(&time) => format!("newest activity {} UTC", date_text(Some(time))),
            None => "newest activity unknown".into(),
        });
        lines.push(Line::item(parts.join(" · ")));
        // Without a known project there is nothing to purge.
        if preview.plan.provider == Provider::Claude
            && matches!(request, Request::Delete(_) | Request::DeleteProject(_))
            && !key.is_empty()
            && preview.totals.get(&key) == Some(&sessions.len())
        {
            lines.push(Line::warning(
                "This keeps the project's memory files and settings entry. Review a project purge \
                 to see what additional project data can be removed.",
            ));
        }
    }
}

fn progress(preview: &Preview, results: &[ItemResult]) -> Vec<Line> {
    let mut lines = Vec::new();
    for (at, operation) in preview.plan.operations.iter().enumerate() {
        let label = preview.subject_label(&operation.subject);
        lines.push(match results.get(at) {
            Some(result) => result_line(result, &label),
            None if at == results.len() => {
                Line::note(icons::ACTIVITY, theme::ACCENT, format!("Working: {label}"))
            }
            None => Line::note(
                icons::CLOCK,
                theme::TEXT_SECONDARY,
                format!("Waiting: {label}"),
            ),
        });
    }
    lines
}

/// It ended as planned, and there is nothing to explain.
fn needs_attention(result: &ItemResult) -> bool {
    result.leftovers.iter().any(|effect| {
        matches!(
            effect,
            EffectResult::Failed(_) | EffectResult::Unverified(_)
        )
    }) || !result.reason.is_empty()
        || !matches!(
            result.status,
            Status::Deleted | Status::Archived | Status::Unarchived
        )
}

fn is_clean(result: &ItemResult) -> bool {
    !needs_attention(result)
}

fn status_text(status: Status) -> &'static str {
    match status {
        Status::Deleted => "Deleted",
        Status::Archived => "Archived",
        Status::Unarchived => "Unarchived",
        Status::Skipped => "Skipped",
        Status::Partial => "Only partly done",
        Status::Failed => "Failed",
        Status::Unsupported => "Not supported",
        Status::Unknown => "Result unknown",
    }
}

fn look(result: &ItemResult) -> (&'static str, Color32) {
    match result.status {
        _ if is_clean(result) => (icons::CHECK, theme::RUNNING),
        Status::Skipped | Status::Unsupported => (icons::X, theme::TEXT_SECONDARY),
        Status::Failed => (icons::ALERT, theme::INTERRUPTED),
        // Also an unknown result, and something that is done, but not as planned.
        _ => (icons::ALERT, theme::WAITING),
    }
}

/// What did not end as planned: one line for each status and reason.
fn problems(preview: &Preview, results: &[ItemResult]) -> Vec<Line> {
    let mut groups: Vec<(&ItemResult, Vec<&Subject>)> = Vec::new();
    for result in results.iter().filter(|r| !is_clean(r)) {
        let same = |r: &ItemResult| (r.status, &r.reason) == (result.status, &result.reason);
        match groups.iter_mut().find(|(first, _)| same(first)) {
            Some((_, items)) => items.push(&result.subject),
            None => groups.push((result, vec![&result.subject])),
        }
    }
    groups.sort_by_key(|(r, _)| r.status == Status::Skipped);
    let line = |(result, items): (&ItemResult, Vec<&Subject>)| {
        let (icon, color) = look(result);
        let status = result_status(result);
        let mut text = format!("{status}: {}", preview.short_label(&items));
        if !result.reason.is_empty() {
            text.push_str(&format!(" · {}", result.reason));
        }
        Line::short(icon, color, text)
    };
    groups.into_iter().map(line).collect()
}

fn result_line(result: &ItemResult, label: &str) -> Line {
    let (icon, color) = look(result);
    Line::note(icon, color, format!("{}: {label}", result_status(result)))
}

fn result_status(result: &ItemResult) -> &'static str {
    if result.status == Status::Deleted {
        if result.leftovers.iter().any(|effect| {
            matches!(
                effect,
                EffectResult::Failed(_) | EffectResult::Unverified(_)
            )
        }) {
            return "Deleted · cleanup incomplete or unverified";
        }
        if !result.leftovers.is_empty() {
            return "Deleted · protected data kept";
        }
    }
    status_text(result.status)
}

/// How many results there are of each kind.
fn totals(provider: Provider, results: &[ItemResult]) -> String {
    let mut counts = BTreeMap::new();
    for result in results {
        *counts.entry(result_status(result)).or_insert(0) += 1;
    }
    let mut parts = vec![name(provider).to_owned()];
    parts.extend(
        counts
            .into_iter()
            .map(|(status, count)| format!("{status}: {count}")),
    );
    parts.join(" · ")
}

/// How many sessions are done, and the space that this freed.
fn affected(request: &Request, preview: &Preview, results: &[ItemResult]) -> String {
    let (done, verb) = match request {
        Request::Archive(_) => (Status::Archived, "archived"),
        Request::Unarchive(_) => (Status::Unarchived, "unarchived"),
        _ => (Status::Deleted, "deleted"),
    };
    let operations = preview.plan.operations.iter().zip(results);
    let operations = operations.filter(|(_, result)| result.status == done);
    let (sessions, _) = counts(
        operations
            .clone()
            .flat_map(|(operation, _)| &operation.sessions),
    );
    let mut parts = Vec::new();
    if sessions > 0 {
        parts.push(format!("{} {verb}", count_text(sessions, "session")));
    }
    let bare_projects = operations
        .filter(|(operation, _)| {
            matches!(operation.subject, Subject::Project(_)) && operation.sessions.is_empty()
        })
        .count();
    if bare_projects > 0 {
        parts.push(format!(
            "Removed project data for {}",
            count_text(bare_projects, "project")
        ));
    }
    if request.deletes() {
        if let Some(freed) = results
            .iter()
            .filter_map(ItemResult::reclaimed)
            .reduce(|a, b| a + b)
        {
            parts.push(format!("{} freed (measured)", size_text(freed)));
        }
        let missing = |r: &&ItemResult| r.status != Status::Skipped && r.reclaimed().is_none();
        let missing = results.iter().filter(missing).count();
        if missing > 0 {
            parts.push(format!("not measured for {}", count_text(missing, "item")));
        }
    }
    parts.join(" · ")
}

/// From the average of the items that are done. The first ones say too little.
fn time_left(elapsed: Duration, done: usize, all: usize) -> Option<String> {
    if done < 3 || done >= all {
        return None;
    }
    let left = elapsed.as_secs_f64() / done as f64 * (all - done) as f64;
    let minutes = (left / 60.0).ceil().max(1.0) as usize;
    Some(format!("About {} left.", count_text(minutes, "minute")))
}

const ALL_DONE: &str = "Everything was done";
const NOTHING_DONE: &str = "Nothing was done";

/// The title, what was confirmed, and the numbers.
fn result_header(
    provider: Provider,
    request: &Request,
    confirmed: &str,
    preview: &Preview,
    results: &[ItemResult],
) -> Vec<String> {
    let nothing = |r: &ItemResult| {
        use Status::{Failed, Skipped, Unsupported};
        matches!(r.status, Failed | Skipped | Unsupported)
    };
    let clean = !results.is_empty() && results.iter().all(is_clean);
    let title = if clean {
        ALL_DONE
    } else if results.iter().all(nothing) {
        NOTHING_DONE
    } else {
        "Not everything was done"
    };
    let mut lines = vec![title.into(), format!("You confirmed: {confirmed}")];
    lines.push(affected(request, preview, results));
    if !clean {
        lines.push(totals(provider, results));
    }
    lines.retain(|line| !line.is_empty());
    lines
}

/// Every result with its reason and what was found afterwards.
fn outcome(
    request: &Request,
    preview: &Preview,
    results: &[ItemResult],
    show_names: bool,
) -> Vec<Line> {
    let mut lines = Vec::new();
    let removed = |r: &ItemResult| matches!(r.status, Status::Deleted | Status::Partial);
    if request.deletes() && results.iter().any(removed) {
        lines.push(Line::text(
            "Only data on this computer was deleted, not server copies.",
        ));
    }
    // What needs attention comes first; `results` itself stays in the order of the operations.
    let mut ordered: Vec<_> = results.iter().enumerate().collect();
    ordered.sort_by_key(|(_, r)| (is_clean(r), r.status == Status::Skipped));
    for (at, result) in ordered {
        let label = if show_names {
            preview.subject_label(&result.subject)
        } else {
            result.subject.to_string()
        };
        lines.push(result_line(result, &label));
        if !result.reason.is_empty() {
            lines.push(Line::text(&result.reason));
        }
        if request.deletes()
            && result.status != Status::Skipped
            && let Some(freed) = result.reclaimed()
        {
            lines.push(Line::text(format!("Freed: {}", size_text(freed))));
        }
        for effect in &result.leftovers {
            let label = match effect {
                EffectResult::Kept(_) => "Protected data kept",
                EffectResult::Failed(_) => "Remaining",
                EffectResult::Unverified(_) => "Could not verify",
            };
            lines.push(Line::text(format!("{label} · {effect}")));
        }
        if let Some(operation) = preview.plan.operations.get(at) {
            let verified = result.status == Status::Deleted;
            if !operation.sessions.is_empty() && request.deletes() {
                for session in &operation.sessions {
                    let label = if show_names {
                        preview.label(&session.id)
                    } else {
                        session.id.clone()
                    };
                    lines.push(Line::text(if verified {
                        format!("Session verified absent · {label}")
                    } else {
                        format!("Session in this operation · {label}")
                    }));
                }
            }
            if verified && request.deletes() {
                if !operation.files.is_empty() || !operation.folders.is_empty() {
                    lines.push(Line::text(format!(
                        "Verified removed · {} and {}",
                        count_text(operation.files.len(), "reviewed file"),
                        count_text(operation.folders.len(), "reviewed folder"),
                    )));
                }
                for edit in &operation.shared_changes {
                    if matches!(
                        edit,
                        SharedEffect::Cleanup(_)
                            | SharedEffect::ClaudePromptFilter { .. }
                            | SharedEffect::ClaudeProjectSettings { .. }
                    ) {
                        lines.push(Line::text(format!("Reviewed effect · {edit}")));
                    }
                }
            }
            if let Some(project) = preview
                .plan
                .batch
                .iter()
                .flat_map(|batch| &batch.projects)
                .find(|row| row.operations.contains(&at))
            {
                lines.push(Line::text(format!(
                    "Project · {}",
                    path_text(&project.path)
                )));
            }
            for kept in operation.kept.iter().filter(|kept| {
                !operation
                    .deferred_results
                    .as_ref()
                    .is_some_and(|d| d.includes_folder(&kept.path))
            }) {
                lines.push(Line::text(format!("Protected · {}", kept_text(kept))));
            }
        }
    }
    let mut seen = HashSet::new();
    let operations = preview.plan.operations.iter().zip(results);
    let done = operations.filter(|(_, result)| result.status != Status::Skipped);
    let unchecked: Vec<_> = done
        .flat_map(|(operation, _)| &operation.exclusions)
        .filter(|line| seen.insert(*line))
        .collect();
    if !unchecked.is_empty() {
        lines.push(Line::heading("Can stay behind, was not checked"));
        lines.extend(
            unchecked
                .into_iter()
                .map(|exclusion| Line::text(exclusion.to_string())),
        );
    }
    if !lists_blocked(preview, results) {
        left_out(&mut lines, preview, show_names);
    }
    lines
}

enum Style {
    Heading,
    Item,
    Text,
    Note(&'static str, Color32),
    /// A note cut off after one line. The details have all of it.
    Short(&'static str, Color32),
}

struct Line {
    style: Style,
    text: String,
}

impl Line {
    fn new(style: Style, text: impl AsRef<str>) -> Self {
        // Names, paths and messages come from other programs.
        let text = text.as_ref().replace(char::is_control, "\u{fffd}");
        Self { style, text }
    }

    fn heading(text: impl AsRef<str>) -> Self {
        Self::new(Style::Heading, text)
    }

    fn item(text: impl AsRef<str>) -> Self {
        Self::new(Style::Item, text)
    }

    fn text(text: impl AsRef<str>) -> Self {
        Self::new(Style::Text, text)
    }

    fn note(icon: &'static str, color: Color32, text: impl AsRef<str>) -> Self {
        Self::new(Style::Note(icon, color), text)
    }

    fn short(icon: &'static str, color: Color32, text: impl AsRef<str>) -> Self {
        Self::new(Style::Short(icon, color), text)
    }

    fn warning(text: impl AsRef<str>) -> Self {
        Self::note(icons::ALERT, theme::WAITING, text)
    }

    /// Font, color, space at the left and space above.
    fn look(&self) -> (FontId, Color32, f32, f32) {
        let body = FontId::proportional(theme::BODY);
        match self.style {
            Style::Heading => (
                fonts::semibold(theme::HEADING),
                theme::TEXT_SECONDARY,
                0.0,
                theme::S4,
            ),
            Style::Item => (body, theme::TEXT_PRIMARY, 0.0, theme::S2),
            Style::Text => (body, theme::TEXT_SECONDARY, 20.0, 2.0),
            Style::Note(_, color) => (body, color, 20.0, theme::S2),
            Style::Short(_, color) => (body, color, 20.0, theme::S1),
        }
    }
}

/// Wrapped lines of which only the visible ones are drawn.
#[derive(Default)]
struct Lines {
    lines: Vec<Line>,
    /// Where each line ends, for this width.
    ends: Vec<f32>,
    width: f32,
}

impl Lines {
    fn new(lines: Vec<Line>) -> Self {
        Self {
            lines,
            ..Self::default()
        }
    }

    // shortcut: a new width measures every line in one frame; measure in steps if a plan with tens
    // of thousands of files makes resizing slow.
    fn measure(&mut self, ui: &Ui, width: f32) {
        self.width = width;
        let mut end = 0.0;
        let ends = self.lines.iter().map(|line| {
            let (font, color, left, above) = line.look();
            let text = line.text.clone();
            let width = match line.style {
                Style::Short(..) => f32::INFINITY,
                _ => width - left,
            };
            let galley = ui.painter().layout(text, font, color, width);
            end += above + galley.size().y;
            end
        });
        self.ends = ends.collect();
    }

    /// Inside a scroll area.
    fn show(&mut self, ui: &mut Ui) {
        if self.lines.is_empty() {
            return;
        }
        let width = ui.available_width();
        let known = self.width == width && self.ends.len() == self.lines.len();
        if !known {
            self.measure(ui, width);
            // The modal takes its size after the first frame, so only the next one counts.
            ui.ctx().request_repaint();
        }
        let height = self.ends.last().copied().unwrap_or_default();
        let (all, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
        let clip = ui.clip_rect().translate(-all.min.to_vec2());
        let visible = clip.y_range();
        let first = self.ends.partition_point(|end| *end < visible.min);
        for (at, line) in self.lines.iter().enumerate().skip(first) {
            let start = at.checked_sub(1).map_or(0.0, |before| self.ends[before]);
            if start > visible.max {
                break;
            }
            let (font, color, left, above) = line.look();
            let rect = Rect::from_min_max(
                pos2(all.left() + left, all.top() + start + above),
                pos2(all.right(), all.top() + self.ends[at]),
            );
            if let Style::Note(icon, color) | Style::Short(icon, color) = line.style {
                ui.painter().text(
                    rect.min - vec2(left, -1.0),
                    egui::Align2::LEFT_TOP,
                    icon,
                    fonts::icon(theme::BODY),
                    color,
                );
            }
            ui.scope_builder(UiBuilder::new().max_rect(rect).id_salt(at), |ui| {
                let label = egui::Label::new(RichText::new(&line.text).font(font).color(color));
                ui.add(match line.style {
                    Style::Short(..) => label.truncate(),
                    _ => label.wrap(),
                });
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deleted_item_can_still_have_unverified_effects() {
        let mut result = ItemResult {
            subject: Subject::session("reviewed"),
            status: Status::Deleted,
            leftovers: vec![EffectResult::Kept("shared".into())],
            reason: String::new(),
            before: None,
            after: None,
        };
        assert!(is_clean(&result));
        result
            .leftovers
            .push(EffectResult::Unverified("busy".into()));
        assert!(!is_clean(&result));
        assert_eq!(
            result_status(&result),
            "Deleted · cleanup incomplete or unverified"
        );
    }

    #[test]
    fn the_time_left_follows_the_average() {
        let left = |secs, done, all| time_left(Duration::from_secs(secs), done, all);
        assert_eq!(left(60, 2, 9), None);
        assert_eq!(left(90, 3, 13).as_deref(), Some("About 5 minutes left."));
        assert_eq!(left(90, 3, 3), None);
    }
}
