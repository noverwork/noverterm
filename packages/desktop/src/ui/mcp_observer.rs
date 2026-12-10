//! Command transcript and per-run desktop controls for one saved host.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::Local;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex, Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::mcp::{self, terminal_text};
use crate::runtime::ssh::observation::{
    CommandPhase, Observation, ObservationOutput, ObservationSnapshot,
};
use crate::ui::bridge::backend;
use crate::ui::i18n::{t, tf};
use crate::ui::icons::lucide;
use crate::ui::store::{store, Store};
use crate::ui::terminal::observed_terminal;
use crate::ui::theme;

const FRAME_INTERVAL: Duration = Duration::from_millis(50);

actions!(mcp_observer, [InterruptCommand]);

pub(super) fn bind_keys(cx: &mut App) {
    cx.bind_keys([KeyBinding::new(
        "ctrl-c",
        InterruptCommand,
        Some("McpCommand && !Input"),
    )]);
}

pub(super) fn observer_status(busy: bool) -> SharedString {
    if busy {
        t("MCP running")
    } else {
        t("MCP observer")
    }
}

pub(super) struct McpObserverView {
    host: String,
    store: Entity<Store>,
    blocks: Vec<Entity<CommandBlock>>,
    transcript: ListState,
    _updates: Task<()>,
    _store_changes: Subscription,
}

impl McpObserverView {
    pub fn new(host: String, cx: &mut Context<Self>) -> Self {
        let store = store(cx);
        let store_changes = cx.observe(&store, |this, _, cx| this.sync_blocks(cx));
        let updates = cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(FRAME_INTERVAL).await;
            if this.update(cx, Self::refresh_output).is_err() {
                break;
            }
        });
        let transcript = ListState::new(0, ListAlignment::Top, px(240.));
        transcript.set_follow_mode(FollowMode::Tail);
        let mut view = Self {
            host,
            store,
            blocks: Vec::new(),
            transcript,
            _updates: updates,
            _store_changes: store_changes,
        };
        view.sync_blocks(cx);
        view
    }

    fn sync_blocks(&mut self, cx: &mut Context<Self>) {
        let runs: Vec<_> = self
            .store
            .read(cx)
            .observations
            .runs()
            .into_iter()
            .filter(|run| run.host.id == self.host)
            .collect();
        let retained: HashSet<_> = runs.iter().map(|run| run.id.as_str()).collect();
        // The backend appends new runs and evicts completed ones. Preserve the
        // surviving items so their positions and scroll anchor stay intact.
        for index in (0..self.blocks.len()).rev() {
            if !retained.contains(self.blocks[index].read(cx).run.id.as_str()) {
                self.blocks.remove(index);
                self.transcript.splice(index..index + 1, 0);
            }
        }
        let start = self.blocks.len();
        self.blocks.extend(
            runs.into_iter()
                .skip(start)
                .map(|run| cx.new(|cx| CommandBlock::new(run, self.transcript.clone(), cx))),
        );
        if start < self.blocks.len() {
            self.transcript.splice_focusable(
                start..start,
                self.blocks[start..]
                    .iter()
                    .map(|block| Some(block.read(cx).focus.clone())),
            );
        }
        self.refresh_output(cx);
        cx.notify();
    }

    fn refresh_output(&mut self, cx: &mut Context<Self>) {
        let mut updated = false;
        for (index, block) in self.blocks.iter().enumerate() {
            if block.read(cx).snapshot.phase.active() && block.update(cx, CommandBlock::refresh) {
                self.transcript.remeasure_items(index..index + 1);
                updated = true;
            }
        }
        if updated {
            cx.notify();
        }
    }
}

impl Render for McpObserverView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let host = store.observer_tabs.iter().find(|host| host.id == self.host);
        let busy = self
            .blocks
            .iter()
            .any(|block| block.read(cx).snapshot.phase.active());
        let controls = self
            .blocks
            .iter()
            .any(|block| block.read(cx).snapshot.can_interrupt);
        let header = h_flex()
            .flex_shrink_0()
            .min_w_0()
            .gap_3()
            .px_4()
            .py_2()
            .text_xs()
            .bg(theme::RAIL)
            .border_b_1()
            .border_color(theme::hairline())
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .child(host.map(|host| host.name.clone()).unwrap_or_default()),
            )
            .children(host.map(|host| {
                let target = host.target.clone();
                div()
                    .id("observer-target")
                    .min_w_0()
                    .truncate()
                    .text_color(theme::STENCIL_MUTE)
                    .child(target.clone())
                    .tooltip(move |window, cx| Tooltip::new(target.clone()).build(window, cx))
            }))
            .child(div().flex_1())
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_1()
                    .text_color(if busy {
                        theme::AMBER_TEXT
                    } else {
                        theme::STENCIL_MUTE
                    })
                    .when(busy, |label| label.child(div().size_1p5().bg(theme::AMBER)))
                    .child(observer_status(busy)),
            )
            .when(!controls, |header| {
                header.child(
                    div()
                        .flex_shrink_0()
                        .text_color(theme::STENCIL_MUTE)
                        .child(t("Read only")),
                )
            });
        let transcript = if self.blocks.is_empty() {
            div()
                .p_4()
                .text_color(theme::STENCIL_MUTE)
                .child(t("No recent MCP commands for this host."))
                .into_any_element()
        } else {
            let blocks = self.blocks.clone();
            list(self.transcript.clone(), move |index, _, _| {
                blocks[index].clone().into_any_element()
            })
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .into_any_element()
        };
        v_flex()
            .size_full()
            .min_h_0()
            .min_w_0()
            .bg(theme::TERMINAL_INK)
            .child(header)
            .child(transcript)
    }
}

struct CommandBlock {
    run: Arc<Observation>,
    snapshot: ObservationSnapshot,
    text: SharedString,
    focus: FocusHandle,
    transcript: ListState,
    input: Option<CommandComposer>,
    sending_input: bool,
    interrupting: bool,
    control_error: Option<SharedString>,
}

struct CommandComposer {
    state: Entity<InputState>,
    _enter: Subscription,
}

enum Intervention {
    Interrupt,
    Input(String),
}

impl CommandBlock {
    fn new(run: Arc<Observation>, transcript: ListState, cx: &mut Context<Self>) -> Self {
        let snapshot = run.snapshot(None).expect("initial command snapshot");
        let text = Self::transcript_text(&snapshot.output);
        Self {
            run,
            snapshot,
            text,
            focus: cx.focus_handle().tab_stop(true),
            transcript,
            input: None,
            sending_input: false,
            interrupting: false,
            control_error: None,
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(snapshot) = self.run.snapshot(Some(self.snapshot.revision)) else {
            return false;
        };
        self.text = Self::transcript_text(&snapshot.output);
        if !snapshot.can_send_input {
            self.input = None;
        }
        self.snapshot = snapshot;
        cx.notify();
        true
    }

    fn transcript_text(output: &ObservationOutput) -> SharedString {
        match output {
            ObservationOutput::Text { bytes, .. } => terminal_text(bytes).into(),
            ObservationOutput::Pty(_) => SharedString::default(),
        }
    }

    fn copy_output(&self, cx: &mut Context<Self>) {
        let text = match &self.snapshot.output {
            ObservationOutput::Text { .. } => self.text.to_string(),
            ObservationOutput::Pty(frame) => frame.text(),
        };
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn toggle_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.snapshot.can_send_input || self.sending_input {
            return;
        }
        if self.input.take().is_some() {
            self.focus.focus(window, cx);
        } else {
            let state =
                cx.new(|cx| InputState::new(window, cx).placeholder(t("Input for this command")));
            let enter = cx.subscribe_in(&state, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.send_input(window, cx);
                }
            });
            state.update(cx, |state, cx| state.focus(window, cx));
            self.input = Some(CommandComposer {
                state,
                _enter: enter,
            });
        }
        self.transcript.remeasure();
        cx.notify();
    }

    fn send_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.input {
            let line = input.state.read(cx).value().to_string();
            self.intervene(Intervention::Input(line), window, cx);
        }
    }

    fn intervene(&mut self, action: Intervention, window: &mut Window, cx: &mut Context<Self>) {
        let is_input = matches!(action, Intervention::Input(_));
        if is_input {
            if !self.snapshot.can_send_input || self.sending_input {
                return;
            }
            self.sending_input = true;
        } else {
            if !self.snapshot.can_interrupt || self.interrupting {
                return;
            }
            self.interrupting = true;
        }
        self.control_error = None;
        self.transcript.remeasure();
        cx.notify();
        let app = store(cx).read(cx).app();
        let id = self.run.id.clone();
        cx.spawn_in(window, async move |this, cx| {
            let sent = backend(async move {
                match action {
                    Intervention::Interrupt => mcp::mcp_interrupt_command(app, id).await,
                    Intervention::Input(line) => mcp::mcp_send_command_input(app, id, line).await,
                }
            })
            .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if is_input {
                    this.sending_input = false;
                } else {
                    this.interrupting = false;
                }
                match sent {
                    Ok(()) if is_input => {
                        if let Some(input) = &this.input {
                            input
                                .state
                                .update(cx, |state, cx| state.set_value("", window, cx));
                        }
                    }
                    Ok(()) => {}
                    Err(error) => this.control_error = Some(error.into()),
                }
                this.transcript.remeasure();
                cx.notify();
            });
        })
        .detach();
    }
}

fn phase_label(phase: &CommandPhase) -> (SharedString, Rgba) {
    match phase {
        CommandPhase::Connecting => (t("Connecting"), theme::AMBER_TEXT),
        CommandPhase::Running => (t("Running"), theme::AMBER_TEXT),
        CommandPhase::Finished(code) => (
            tf("Exit {code}", &[("code", &code.to_string())]),
            if *code == 0 {
                theme::STENCIL_MUTE
            } else {
                theme::RED_TEXT
            },
        ),
        CommandPhase::Signaled(signal) => (
            tf("Exit signal {signal}", &[("signal", signal)]),
            theme::RED_TEXT,
        ),
        CommandPhase::Failed(_) => (t("Failed"), theme::RED_TEXT),
        CommandPhase::TimedOut(_) => (t("Timed out"), theme::RED_TEXT),
        CommandPhase::Stopped => (t("Stopped"), theme::STENCIL_MUTE),
    }
}

impl Render for CommandBlock {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (status, tone) = phase_label(&self.snapshot.phase);
        let started = self
            .run
            .started_at
            .with_timezone(&Local)
            .format("%H:%M:%S")
            .to_string();
        let header =
            h_flex()
                .min_w_0()
                .items_start()
                .gap_2()
                .child(div().flex_shrink_0().text_color(tone).child("$"))
                .child(
                    div()
                        .id("command-text")
                        .flex_1()
                        .min_w_0()
                        .on_click(cx.listener(|this, _, window, cx| this.focus.focus(window, cx)))
                        .child(self.run.command.clone()),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_2()
                        .text_xs()
                        .child(div().text_color(theme::STENCIL_MUTE).child(started))
                        .child(div().text_color(tone).child(status))
                        .when(self.snapshot.can_send_input, |row| {
                            row.child(
                                Button::new("toggle-input")
                                    .ghost()
                                    .xsmall()
                                    .label(if self.input.is_some() {
                                        t("Close input")
                                    } else {
                                        t("Send input")
                                    })
                                    .disabled(self.sending_input)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_input(window, cx)
                                    })),
                            )
                        })
                        .when(self.snapshot.can_interrupt, |row| {
                            row.child(
                                Button::new("interrupt")
                                    .outline()
                                    .xsmall()
                                    .label(t("Interrupt"))
                                    .tooltip(t("Interrupt (Ctrl+C)"))
                                    .disabled(self.interrupting)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.focus.focus(window, cx);
                                        this.intervene(Intervention::Interrupt, window, cx);
                                    })),
                            )
                        })
                        .child(
                            Button::new("copy-output")
                                .ghost()
                                .xsmall()
                                .icon(lucide("copy"))
                                .tooltip(t("Copy output"))
                                .disabled(
                                    matches!(self.snapshot.output, ObservationOutput::Text { .. })
                                        && self.text.is_empty(),
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.copy_output(cx))),
                        ),
                );
        let display_text = self
            .text
            .strip_suffix('\n')
            .map(SharedString::from)
            .unwrap_or_else(|| self.text.clone());
        let output = match &self.snapshot.output {
            ObservationOutput::Text { truncated, .. } => v_flex()
                .gap_1()
                .min_w_0()
                .when(*truncated, |panel| {
                    panel.child(
                        div()
                            .text_xs()
                            .text_color(theme::AMBER_TEXT)
                            .child(t("Earlier output truncated")),
                    )
                })
                .when(!display_text.is_empty(), |panel| panel.child(display_text))
                .into_any_element(),
            ObservationOutput::Pty(frame) => div()
                .id("pty")
                .min_w_0()
                .w_full()
                // Reserve room for the command and adjacent transcript entries.
                .max_h(window.viewport_size().height * 0.6)
                .overflow_scroll()
                .child(observed_terminal(
                    frame.clone(),
                    &store(cx).read(cx).terminal_config(),
                    window,
                ))
                .into_any_element(),
        };
        let mut block = v_flex()
            .id(SharedString::from(self.run.id.clone()))
            .track_focus(&self.focus)
            .key_context("McpCommand")
            .on_action(cx.listener(|this, _: &InterruptCommand, window, cx| {
                if this.focus.is_focused(window) {
                    this.intervene(Intervention::Interrupt, window, cx);
                }
            }))
            .w_full()
            .min_w_0()
            .gap_1()
            .px_4()
            .py_2()
            .text_sm()
            .border_b_1()
            .border_color(
                if self.focus.is_focused(window) && self.snapshot.can_interrupt {
                    theme::AMBER
                } else {
                    theme::hairline()
                },
            )
            .child(header)
            .child(output);
        if let CommandPhase::Failed(error) | CommandPhase::TimedOut(error) = &self.snapshot.phase {
            block = block.child(
                div()
                    .text_xs()
                    .text_color(theme::RED_TEXT)
                    .child(error.clone()),
            );
        }
        if self.snapshot.stdin_writes > 0
            || self.snapshot.stdin_closed
            || self.snapshot.desktop_inputs > 0
            || self.snapshot.interrupts_sent > 0
        {
            block = block.child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .text_xs()
                    .text_color(theme::STENCIL_MUTE)
                    .when(self.snapshot.stdin_writes > 0, |row| {
                        row.child(tf(
                            "Input sent ({count})",
                            &[("count", &self.snapshot.stdin_writes.to_string())],
                        ))
                    })
                    .when(self.snapshot.stdin_closed, |row| {
                        row.child(t("stdin closed"))
                    })
                    .when(self.snapshot.desktop_inputs > 0, |row| {
                        row.child(tf(
                            "Desktop input sent ({count})",
                            &[("count", &self.snapshot.desktop_inputs.to_string())],
                        ))
                    })
                    .when(self.snapshot.interrupts_sent > 0, |row| {
                        row.child(div().text_color(theme::AMBER_TEXT).child(tf(
                            "Interrupt sent ({count})",
                            &[("count", &self.snapshot.interrupts_sent.to_string())],
                        )))
                    }),
            );
        }
        if let Some(input) = &self.input {
            block = block.child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&input.state).disabled(self.sending_input)),
                    )
                    .child(
                        Button::new("submit-input")
                            .outline()
                            .small()
                            .label(t("Send"))
                            .disabled(self.sending_input)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.send_input(window, cx)),
                            ),
                    ),
            );
        }
        if let Some(error) = &self.control_error {
            block = block.child(
                div()
                    .text_xs()
                    .text_color(theme::RED_TEXT)
                    .child(error.clone()),
            );
        }
        block
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::AppHandle;
    use crate::mcp::McpState;
    use crate::runtime::ssh::observation::ObservedHost;
    use crate::runtime::ssh::test_interrupt_receiver;
    use crate::runtime::terminal_output::TerminalOutput;

    #[::core::prelude::v1::test]
    fn transcript_keeps_its_anchor_and_interrupts_only_the_focused_command() {
        let app = AppHandle::default();
        let directory = tempfile::tempdir().unwrap();
        app.manage(crate::store::test_pool(&directory));
        app.manage(McpState::default());
        app.manage(TerminalOutput::default());
        let log = app.state::<McpState>().observations.clone();
        let host = ObservedHost {
            id: "host".into(),
            name: "API-01".into(),
            target: "deploy@api-01:22".into(),
        };
        let first = log.start("first".into(), host.clone(), "first command", false);
        let second = log.start("second".into(), host, "second command", false);
        let mut first_interrupts = test_interrupt_receiver(&first);
        let mut second_interrupts = test_interrupt_receiver(&second);
        first.data(b"first response\n");
        first.data(b"warning\n");
        first.data(b"more response\n");
        second.data(b"second response\n".repeat(90).as_slice());

        let mut test = TestAppContext::single();
        test.update(|cx| crate::ui::init(app, cx));
        let (window, view) = test.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|cx| McpObserverView::new("host".into(), cx))
            })
            .unwrap()
        });
        let draw = |test: &mut TestAppContext| {
            test.update_window(window, |_, window, cx| {
                window.refresh();
                let _ = window.draw(cx);
            })
            .unwrap();
        };
        draw(&mut test);
        let (state, first_block, second_block) = test.update(|cx| {
            let view = view.read(cx);
            assert_eq!(view.blocks.len(), 2);
            (
                view.transcript.clone(),
                view.blocks[0].clone(),
                view.blocks[1].clone(),
            )
        });
        test.update(|cx| first_block.update(cx, |block, cx| block.copy_output(cx)));
        assert_eq!(
            test.read_from_clipboard().unwrap().text().unwrap(),
            "first response\nwarning\nmore response\n"
        );
        assert!(state.is_following_tail());

        state.scroll_by(px(-500.));
        draw(&mut test);
        assert!(!state.is_following_tail());
        let anchor = state.logical_scroll_top();
        let second_revision = test.update(|cx| second_block.read(cx).snapshot.revision);
        first.data(b"new line above the viewport\n");
        test.update(|cx| view.update(cx, McpObserverView::refresh_output));
        draw(&mut test);
        assert_eq!(state.logical_scroll_top(), anchor);
        assert_eq!(
            test.update(|cx| second_block.read(cx).snapshot.revision),
            second_revision
        );
        assert!(!state.is_following_tail());

        test.update_window(window, |_, window, cx| {
            window.activate_window();
            second_block.update(cx, |block, cx| block.toggle_input(window, cx));
        })
        .unwrap();
        draw(&mut test);
        test.simulate_keystrokes(window, "ctrl-c");
        assert!(!test.update(|cx| second_block.read(cx).interrupting));
        assert!(second_interrupts.try_recv().is_err());

        test.update_window(window, |_, window, cx| {
            second_block.update(cx, |block, cx| block.toggle_input(window, cx));
        })
        .unwrap();
        draw(&mut test);
        test.simulate_keystrokes(window, "ctrl-c");
        let request = crate::app::runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(2), second_interrupts.recv())
                .await
                .expect("interrupt for the focused block")
                .unwrap()
        });
        assert!(first_interrupts.try_recv().is_err());
        request.send(Ok(())).unwrap();
    }
}
