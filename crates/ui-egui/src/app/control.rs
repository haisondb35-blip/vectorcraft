use craft::automation::ControlChannel;
use craft::automation::screenshot::{DocumentId, Finished, settle_ms};
use craft::ui::dialog::{DialogId, HeldOk};
use craft::ui::runtime::windows::WindowHost;
use serde_json::json;
use vectorcraft_engine::file_access::AutomationRoots;

use super::{VectorcraftApp, file_access};
use crate::control;
use crate::services::WriteFn;

/// Writes a capture's PNG where the app's file authority allows: through the host's writer, inside
/// the automation roots. An error shows the `path` sent as its file name only when it lies outside
/// the read root, as every reply does (`hiding`).
fn write_automation_file(
    roots: Option<&std::sync::Arc<AutomationRoots>>,
    write: &mut Option<WriteFn>,
    hiding: &control::Hiding,
    path: &str,
    png: &[u8],
) -> Result<(), String> {
    file_access::confine(roots, || {
        let written = match write {
            Some(write) => write(path, png),
            None => Err("no writer configured".to_owned()),
        };
        written.map_err(|error| hiding.hide_error(&error, &json!({"path": path})))
    })
}

/// Whether the `ui.dialog.*` request `req`, answered with `answer`, may have left something for the next dialog pump. A
/// refused one changed no dialog, except a `ui.dialog.set` whose `action` is `confirm` or `cancel`: its fields may be set
/// before its answer is refused. Any other `action` is refused before a field is set. A request that stopped with a panic
/// may have changed any dialog.
fn leaves_dialog_work(req: &craft::automation::ControlRequest, answer: &Result<craft::automation::Reply, String>) -> bool {
    match answer {
        Ok(craft::automation::Reply::Done(reply)) if reply["ok"] == false => {
            reply["error"].as_str().is_some_and(|error| error.starts_with(control::INTERNAL_ERROR))
                || (req.method == "ui.dialog.set" && matches!(req.params["action"].as_str(), Some("confirm" | "cancel")))
        }
        _ => true,
    }
}

/// Whether `req` runs a command that cancels files being opened or placed.
fn cancels_reading(req: &craft::automation::ControlRequest) -> bool {
    let command = req.params["command"].as_str().or(req.params["id"].as_str());
    matches!(req.method.as_str(), "engine.execute" | "ui.menu.invoke" | "command") && matches!(command, Some("file.cancelOpen" | "file.cancelPlace"))
}

/// The work that control requests left to the dialog pumps ([`VectorcraftApp::with_dialog_origin`]).
#[derive(Default)]
pub(crate) struct DialogWork {
    /// A `ui.dialog.*` request changed a dialog and no pump has taken what it left there yet.
    due: bool,
    /// A dialog pump, or what one left for later, runs as a control request, with no request waiting for what it tells.
    pumping: bool,
    /// The openings whose held OK automation gave, until the app has refused it or closed the dialog.
    automated: Vec<HeldOpening>,
    /// The openings whose held OK the person gave, likewise.
    person: Vec<HeldOpening>,
}

/// A dialog's opening: the tag of its egui context, whose host numbers its own openings, the dialog and its serial.
type HeldOpening = (u64, DialogId, u64);

impl DialogWork {
    /// Whether the dialogs hold an answer that a control request gave.
    fn is_automated(&self) -> bool {
        self.due || !self.automated.is_empty()
    }

    /// Whether what runs now goes on for a control request that may have been answered already.
    pub(crate) fn after_reply(&self) -> bool {
        self.pumping
    }

    /// Files each opening of `held` that is new since the last pump under who gave its OK, and drops those that are
    /// no longer held.
    fn note(&mut self, held: Vec<HeldOpening>, automated: bool) {
        self.automated.retain(|opening| held.contains(opening));
        self.person.retain(|opening| held.contains(opening));
        let new = held.into_iter().filter(|opening| !self.automated.contains(opening) && !self.person.contains(opening)).collect::<Vec<_>>();
        if automated { self.automated.extend(new) } else { self.person.extend(new) }
    }
}

impl VectorcraftApp {
    /// Once per host iteration: opens the Claude pane's channel (from the assistant it started),
    /// then, on the control server's channel and the pane's in turn, answers the finished captures
    /// and runs the requests the transport queued, each inside the automation roots. The requests
    /// that wait for injected input are answered by [`Self::poll_input`].
    pub(crate) fn run_control(&mut self, ctx: &egui::Context) {
        // Open from the start and listed for the other Craft apps (once).
        self.assistant.share(ctx);
        // The assistant pane's own channel: requests from the assistant it started.
        if let Some(rx) = self.assistant.control_rx.take() {
            self.assistant_channel = Some(ControlChannel::new(rx));
        }
        self.each_channel(|app, pane, channel| app.run_channel(ctx, pane, channel));
        self.answer_pointer_waits(ctx);
    }

    /// The control server's channel (`pane` false) or the Claude pane's (`pane` true).
    fn channel_slot(&mut self, pane: bool) -> &mut Option<ControlChannel> {
        if pane { &mut self.assistant_channel } else { &mut self.channel }
    }

    /// The request of that channel held back until the synthetic input before it is applied.
    fn deferred_slot(&mut self, pane: bool) -> &mut Option<craft::automation::ControlRequest> {
        if pane { &mut self.assistant_deferred } else { &mut self.deferred_control }
    }

    /// Runs `f` on each open channel (the control server's, then the Claude pane's), with the
    /// channel taken out of the app while `f` runs; `f` is told which one it has.
    fn each_channel(&mut self, mut f: impl FnMut(&mut Self, bool, &mut ControlChannel)) {
        for pane in [false, true] {
            let Some(mut channel) = self.channel_slot(pane).take() else { continue };
            f(self, pane, &mut channel);
            *self.channel_slot(pane) = Some(channel);
        }
    }

    /// [`Self::run_control`] for one channel.
    fn run_channel(&mut self, ctx: &egui::Context, pane: bool, channel: &mut ControlChannel) {
        let host = WindowHost::of(ctx);
        let document = self.document_identity();
        channel.captures.note_windows(&host, document);
        let now = self.instant();
        let finished = channel.captures.drain(now, document);
        self.finish_captures(channel, finished);
        let settle = settle_ms(ctx.global_style().animation_time);
        let mut handled = 0usize;
        let mut waiting_for_first_draw = false;
        while let Some(req) = self.deferred_slot(pane).take().or_else(|| channel.next_request()) {
            // A request held past its deadline is answered as one still queued then.
            if req.deadline.is_some_and(|deadline| self.instant() >= deadline) {
                let _ = req.reply.send(json!({"ok": false, "error": craft::automation::control::expired_error()}));
                continue;
            }
            // `ui.pointer` and `ui.tool.select` act at once, while `ui.key` and other synthetic input reach the tool
            // in a later pass: they wait for that earlier input, so a key pressed during a drag reaches its tool first.
            if matches!(req.method.as_str(), "ui.pointer" | "ui.tool.select") && !host.injected_idle() {
                *self.deferred_slot(pane) = Some(req);
                ctx.request_repaint();
                break;
            }
            // An automation request sees every plug-in the launch loads: what it reads or writes
            // (rendered artwork, file formats, effect lists) would otherwise depend on timing. It
            // waits in the queue while the frames install them, so the window keeps drawing; one
            // held past its deadline meanwhile is answered above as expired. The frame's poll of
            // the loads asks for the next frame.
            if self.session.plugins_loading() {
                *self.deferred_slot(pane) = Some(req);
                break;
            }
            // Nor does it see type laid out while the installed fonts are still being read. The
            // frames asked for meanwhile answer a request past its deadline. A request that cancels a
            // file being read reads no type and doesn't wait. It keeps its place in the queue: ahead
            // of an earlier edit, it could change what that edit acts on.
            let cancels = cancels_reading(&req);
            if self.session.awaits_fonts() && !cancels {
                self.deferred_control = Some(req);
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                break;
            }
            self.session.poll_fonts();
            let _fonts = (!cancels).then(|| vectorcraft_text::FontWait::current().waiting().enter());
            // After a click the menus' states can be a frame or two older than the app: a request waits until a frame has
            // drawn the new ones, and while one waits the next frame reads them. A hidden window draws no frame to wait for.
            if self.menus.behind() && !self.viewport_hidden(ctx) {
                self.deferred_control = Some(req);
                ctx.request_repaint();
                break;
            }
            // Opening a window and capturing it may be queued together, before its first UI pass records
            // its viewport. Keep queue order and let it draw; the deadline above still bounds the wait.
            if req.method == "ui.screenshot" && matches!(self.with_control_origin(|app| control::screenshot_viewport(app, &req.params)), Ok(Ok(None)))
            {
                waiting_for_first_draw = true;
                *self.deferred_slot(pane) = Some(req);
                ctx.request_repaint();
                break;
            }
            let on_dialog = req.method.starts_with("ui.dialog.");
            if on_dialog {
                let automated = self.automation_is_acting();
                self.note_held_oks(automated);
            }
            // Guarded per request: a panic must not stop the requests behind it.
            let answer = self.with_control_origin(|app| control::handle(app, ctx, &req));
            handled += 1;
            if on_dialog {
                self.dialog_work.due |= leaves_dialog_work(&req, &answer);
                self.note_held_oks(true);
            }
            let reply = match answer {
                Ok(reply) => reply,
                Err(msg) => {
                    self.session.set_replaying(false);
                    control::panicked(&msg)
                }
            };
            let document = self.document_identity();
            let now = self.instant();
            self.settle_in(channel, req, reply, document, settle, now);
        }
        // A request above may have closed a dialog whose held OK a confirm waits on.
        if let Some(dialogs) = self.dialogs() {
            dialogs.with(|host| channel.poll_held(host));
        }
        self.forward_held();
        // A capture is issued only after passes settle it, and an idle window runs none; a hidden
        // one runs only this logic unless asked to paint. Newly opened targets also need a UI pass
        // to record their viewport before admission. Its readback finishes only in a later frame,
        // so frames keep coming until it is answered, as production's did. The app answers a held OK
        // only in a pass that pumps the dialogs, so frames also keep coming while a confirm waits on one.
        if waiting_for_first_draw || channel.captures.any_pending() || !self.held_confirms.is_empty() {
            if self.viewport_hidden(ctx) {
                host.paint_while_hidden();
            }
            ctx.request_repaint();
        } else if handled > 0 && self.session.script_running() {
            // A request may have answered the dialog a run waits at, which the app idles for: the
            // next frame takes the answer and the run's next slice.
            ctx.request_repaint();
        }
    }

    /// Whether a control request waits for a later frame or a capture for its window to settle.
    pub(crate) fn control_waits(&self) -> bool {
        self.deferred_control.is_some() || self.channel.as_ref().is_some_and(|channel| channel.captures.any_pending())
    }

    /// The UI phase of a pass egui keeps: counts it for settling and issues the captures that are
    /// due, answering those that expired or lost their window meanwhile.
    pub(crate) fn issue_captures(&mut self, ctx: &egui::Context) {
        let document = self.document_identity();
        let now = self.instant();
        self.each_channel(|app, _, channel| {
            channel.captures.note_pass();
            let finished = channel.captures.issue(&WindowHost::of(ctx), now, document);
            app.finish_captures(channel, finished);
        });
    }

    /// Answers the requests that waited for injected input once the window host has run it, or
    /// fails them when it withdrew the input. Called at the end of a pass, after its UI, or between
    /// passes: called earlier in a pass, it would count the step the pass carries as run, and the
    /// rest of the pass would no longer read as injected (`WindowHost::injected_pass`).
    pub(crate) fn poll_input(&mut self, ctx: &egui::Context) {
        self.each_channel(|_, _, channel| channel.poll_input(&WindowHost::of(ctx)));
    }

    /// Runs a control request or its deferred action within the configured automation roots.
    pub(crate) fn with_control_origin<T>(&mut self, run: impl FnOnce(&mut Self) -> T) -> Result<T, String> {
        let roots = self.automation_roots.clone();
        let answering_control = std::mem::replace(&mut self.ui.answering_control, true);
        let pumping = std::mem::take(&mut self.dialog_work.pumping);
        let answer = file_access::confine(roots.as_ref(), || vectorcraft_engine::guard::catch_panic(|| run(self)));
        self.dialog_work.pumping = pumping;
        self.ui.answering_control = answering_control;
        answer
    }

    /// Runs the dialog `pump` of a pass. The pumps do the work of a dialog's OK after the request that gave it has
    /// returned, so the first pump after a `ui.dialog.*` request runs as that request ([`Self::with_control_origin`]), and
    /// so does each pump while an OK that automation gave is held. The person's own OK has the app's usual access.
    pub(crate) fn with_dialog_origin(&mut self, pump: impl FnOnce(&mut Self)) {
        // The OKs of the requests are filed already: one first seen here came from the pass.
        let automated = self.automation_is_acting();
        self.note_held_oks(automated);
        let pumped = if !self.dialog_work.is_automated() {
            pump(self);
            Ok(())
        } else {
            self.with_control_origin(|app| {
                app.dialog_work.pumping = true;
                pump(app);
            })
        };
        // The rest of a pump that stopped with a panic did not run: the next one still finds what the request left, also
        // when the pump ran for a held OK and had already closed its dialog. Only a pump run as a request's gives `Err`.
        self.dialog_work.due = pumped.is_err();
        self.note_held_oks(automated);
        if let Err(message) = pumped {
            self.caught_panic(&message);
        }
    }

    /// Files the held OKs of the dialogs that were given since the last call under automation or the person.
    fn note_held_oks(&mut self, automated: bool) {
        let context = self.ui_ctx.as_ref().map_or(0, crate::graphics::context_tag);
        let held = self.dialogs().map_or_else(Vec::new, |dialogs| {
            let openings = dialogs.with(|host| host.openings());
            let held = openings.into_iter().filter(|opening| matches!(opening.held, Some(HeldOk::Waiting | HeldOk::Accepted)));
            held.map(|opening| (context, opening.id, opening.serial)).collect()
        });
        self.dialog_work.note(held, automated);
    }

    /// The file-access scope and automation flag of the caller that gave a dialog's answer, for work that takes the answer
    /// ahead of the pass's dialog pump, or in it ([`Self::with_dialog_origin`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn answered_access(&self) -> (file_access::ScopeHandle, bool) {
        use file_access::ScopeHandle;
        if !self.dialog_work.is_automated() {
            return (ScopeHandle::capture(), self.automation_asked());
        }
        (file_access::confine(self.automation_roots.as_ref(), ScopeHandle::capture), true)
    }

    /// Runs `f` as automation's when a request gave the answer it goes on from (`automated`), and tells the user of what
    /// fails ([`Self::reply_tells`]).
    pub(crate) fn after_reply<T>(&mut self, automated: bool, f: impl FnOnce(&mut Self) -> T) -> T {
        if !automated {
            return f(self);
        }
        let before = (self.ui.answering_control, self.dialog_work.pumping);
        (self.ui.answering_control, self.dialog_work.pumping) = (true, true);
        // A panic caught further up (the tick's guard) still turns the flags back.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self)));
        (self.ui.answering_control, self.dialog_work.pumping) = before;
        r.unwrap_or_else(|e| std::panic::resume_unwind(e))
    }

    /// Whether a control request runs whose reply says why its work failed. What a dialog pump runs for a request that
    /// may have been answered already tells the user instead.
    pub(crate) fn reply_tells(&self) -> bool {
        self.ui.answering_control && !self.dialog_work.pumping
    }

    /// Hands the reply to `req` to the control channel ([`ControlChannel::settle_at`]). The app holds the reply of a
    /// confirm that waits for its answer to a dialog's held OK ([`craft::automation::Reply::AfterHeldOk`],
    /// [`control::HeldConfirm`]), and [`Self::poll_held`] sends it.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn settle_control(
        &mut self,
        req: craft::automation::ControlRequest,
        reply: craft::automation::Reply,
        document: Option<DocumentId>,
        settle: f64,
        now: craft::ui::runtime::motion::Instant,
    ) {
        let Some(mut channel) = self.channel.take() else { return };
        self.settle_in(&mut channel, req, reply, document, settle, now);
        self.channel = Some(channel);
    }

    /// `settle_control` (tests) for a channel the caller holds (the Claude pane's, or one taken out of its slot).
    pub(crate) fn settle_in(
        &mut self,
        channel: &mut ControlChannel,
        mut req: craft::automation::ControlRequest,
        reply: craft::automation::Reply,
        document: Option<DocumentId>,
        settle: f64,
        now: craft::ui::runtime::motion::Instant,
    ) {
        let held_set = self.held_set.take();
        let before = std::mem::take(&mut self.held_before);
        if let craft::automation::Reply::AfterHeldOk { dialog, open, .. } = &reply {
            self.held_confirms.push(control::HeldConfirm::hold(&mut req, (*dialog, *open), held_set, before));
        }
        channel.settle_at(req, reply, document, settle, now);
    }

    /// Answers the `ui.dialog.confirm` replies held on a dialog's OK ([`craft::automation::Reply::AfterHeldOk`]) once
    /// the app accepted or refused it, or the dialog closed, each as its request's reply shows it
    /// ([`control::HeldConfirm::forward`]). Called after the dialog pump of a pass, before the next pass's shell
    /// closes a dialog the app accepted, and after the control requests.
    pub(crate) fn poll_held(&mut self) {
        if let Some(dialogs) = self.dialogs() {
            for channel in [self.channel.as_mut(), self.assistant_channel.as_mut()].into_iter().flatten() {
                dialogs.with(|host| channel.poll_held(host));
            }
        }
        self.forward_held();
    }

    /// Sends the replies of the confirms whose dialog the app has answered ([`control::HeldConfirm::forward`]).
    fn forward_held(&mut self) {
        if self.held_confirms.is_empty() {
            return;
        }
        // What a reply hides is read once, and only when an answer has come under a read root.
        let hiding = std::cell::OnceCell::new();
        let roots = self.automation_roots.clone();
        let mut held = std::mem::take(&mut self.held_confirms);
        let app = &*self;
        file_access::confine(roots.as_ref(), || held.retain(|confirm| confirm.forward(|| hiding.get_or_init(|| control::deferred_hiding(app)))));
        self.held_confirms = held;
    }

    /// Answers the `ui.pointer` replies held on the tool's edit ([`control::PointerWait`]). The canvas
    /// checks on the tool each pass it is drawn; this checks too, for passes without it.
    fn answer_pointer_waits(&mut self, ctx: &egui::Context) {
        // Those whose events the canvas's check made go first, before this check makes the input
        // held after them.
        control::answer_pointer_waits(self);
        if self.pointer_waits.is_empty() {
            return;
        }
        if self.session.tool_editing() {
            let r = self.session.tool_poll(self.view_info(), false);
            crate::canvas::apply_requests(self, r);
        }
        control::answer_pointer_waits(self);
        if !self.pointer_waits.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
    }

    /// Replies to finished captures on `channel`; a capture with a path is written by [`write_automation_file`].
    fn finish_captures(&mut self, channel: &mut ControlChannel, finished: Vec<Finished>) {
        if finished.is_empty() {
            return;
        }
        let hiding = control::deferred_hiding(self);
        let roots = self.automation_roots.clone();
        let write = &mut self.services.write;
        channel.finish_captures(finished, &mut |path, png| write_automation_file(roots.as_ref(), write, &hiding, path, png));
    }

    /// The active document's identity: its process-unique uid and revision. A capture records it
    /// at admission and issuance and refuses to answer with a different document or undo state.
    pub(super) fn document_identity(&self) -> Option<DocumentId> {
        self.session.active().map(|document| DocumentId::new(document.uid, document.revision))
    }
}
