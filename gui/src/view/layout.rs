use std::path::Path;

use ext4_to_ntfs::adapters::Filesystem;
use gpui::prelude::FluentBuilder;
use gpui::{
    div, px, rgb, AnyElement, ClipboardItem, Context, ExternalPaths, InteractiveElement,
    IntoElement, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Window,
};

use super::{Converter, NextControl, PreviousControl, State};

const TEXT: u32 = 0xebf2fc;
const MUTED: u32 = 0x9baec6;
const BG: u32 = 0x0c1420;
const CARD: u32 = 0x142031;
const BORDER: u32 = 0x2a3d54;
const ACCENT: u32 = 0x76e5c1;
const GOOD: u32 = 0xa7e9cd;
const WARN: u32 = 0xffcc8d;
const ERROR: u32 = 0xffa8ad;

impl Converter {
    fn selection(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locked = self.controls_locked();
        let mut form = card()
            .child(section_title("Source"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div().truncate().child(
                                    self.image
                                        .as_ref()
                                        .and_then(|img| img.path.file_name())
                                        .map(|name| name.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| "No source selected".into()),
                                ),
                            )
                            .child(div().text_sm().text_color(rgb(MUTED)).child(
                                self.image.as_ref().map_or(
                                    "Select a partition or open an image".into(),
                                    |img| {
                                        format!(
                                            "{}  ·  {:.1} MiB",
                                            img.filesystem,
                                            img.bytes as f64 / 1_048_576.
                                        )
                                    },
                                ),
                            ))
                            .children(self.image.as_ref().and_then(|img| img.path.parent()).map(
                                |parent| {
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .text_color(rgb(MUTED))
                                        .child(display(parent))
                                },
                            )),
                    )
                    .child(button(
                        "browse-image",
                        "Open image…",
                        false,
                        !locked,
                        cx.listener(|this, _, _, cx| this.browse_image(cx)),
                    ))
                    .child(button(
                        "browse-partitions",
                        "Partitions",
                        self.partitions.is_some(),
                        !locked,
                        cx.listener(|this, _, _, cx| this.browse_partitions(cx)),
                    )),
            )
            .children(self.partitions.as_ref().map(|devices| {
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(devices.is_empty(), |list| {
                        list.child("No GPT partitions found")
                    })
                    .children(devices.iter().enumerate().map(|(index, device)| {
                        let selected = device.clone();
                        let recovery = device.clone();
                        let detail = if device.mounted {
                            "Mounted".into()
                        } else {
                            device.filesystem.map_or_else(
                                || "Unknown filesystem".into(),
                                |kind| kind.to_string(),
                            )
                        };
                        div()
                            .id(("partition", index))
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .text_sm()
                                    .child(div().truncate().child(display(&device.path)))
                                    .child(div().text_xs().text_color(rgb(MUTED)).child(format!(
                                        "{detail} · {:.1} MiB",
                                        device.bytes as f64 / 1_048_576.
                                    ))),
                            )
                            .child(button(
                                "select",
                                "Select",
                                false,
                                !locked && !device.mounted && device.filesystem.is_some(),
                                cx.listener(move |this, _, _, cx| {
                                    match crate::job::Image::from_partition(selected.clone()) {
                                        Ok(image) => this.select_source(image),
                                        Err(err) => {
                                            this.state =
                                                State::Failed(crate::job::Failure::from_error(err))
                                        }
                                    }
                                    cx.notify();
                                }),
                            ))
                            .child(button(
                                "recover",
                                "Recover…",
                                false,
                                !locked && !device.mounted,
                                cx.listener(move |this, _, _, cx| {
                                    this.pending_recovery = Some(recovery.clone());
                                    cx.notify();
                                }),
                            ))
                    }))
            }))
            .child(div().h(px(1.)).bg(rgb(BORDER)))
            .child(section_title("Target filesystem"))
            .child(
                div().flex().gap_2().children(
                    [
                        (Filesystem::Ext4, "ext4"),
                        (Filesystem::Ntfs, "NTFS"),
                        (Filesystem::Btrfs, "Btrfs"),
                    ]
                    .into_iter()
                    .map(|(target, label)| {
                        let enabled = !locked
                            && self
                                .image
                                .as_ref()
                                .is_some_and(|img| img.filesystem != target);
                        button(
                            label,
                            label,
                            self.target == Some(target),
                            enabled,
                            cx.listener(move |this, _, _, cx| {
                                this.target = Some(target);
                                this.allow_loss = false;
                                this.allow_skipped = false;
                                this.output = None;
                                this.clear_validation();
                                cx.notify();
                            }),
                        )
                    }),
                ),
            );
        if self.new_output() {
            form = form.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .text_color(rgb(MUTED))
                            .child(
                                self.output
                                    .as_ref()
                                    .map(|path| display(path))
                                    .unwrap_or_else(|| "Choose an output image".into()),
                            ),
                    )
                    .child(button(
                        "browse-output",
                        "Save as…",
                        false,
                        !locked,
                        cx.listener(|this, _, _, cx| this.browse_output(cx)),
                    )),
            );
        } else if self.target.is_some() {
            let detail = if self.partition_selected() {
                "Converts this partition in place. Recovery data uses space after the existing filesystem."
            } else {
                "Replaces this image after verification."
            };
            form = form.child(div().text_sm().text_color(rgb(MUTED)).child(detail));
        }
        form.child(div().h(px(1.)).bg(rgb(BORDER)))
            .child(toggle(
                "admin",
                "Use administrator permissions",
                self.admin,
                !locked && !self.partition_selected(),
                cx.listener(|this, _, _, cx| {
                    this.admin = !this.admin;
                    this.clear_validation();
                    cx.notify();
                }),
            ))
            .when(self.target.is_some() && if self.partition_selected() {
                self.image.as_ref().is_some_and(|image| image.filesystem == Filesystem::Ntfs)
            } else {
                !self.new_output()
            }, |form| {
                let label = if self.partition_selected() {
                    if self.target == Some(Filesystem::Btrfs) {
                        "Allow replacement of Windows ownership, ACLs, creation and change times"
                    } else {
                        "Allow replacement of Windows ownership and ACLs"
                    }
                } else {
                    "Allow metadata loss"
                };
                form.child(toggle(
                    "allow-loss",
                    label,
                    self.allow_loss,
                    !locked,
                    cx.listener(|this, _, _, cx| {
                        this.allow_loss = !this.allow_loss;
                        this.clear_validation();
                        cx.notify();
                    }),
                ))
            })
            .when(self.target == Some(Filesystem::Ntfs) && !self.partition_selected(), |form| {
                form.child(toggle(
                    "allow-skips",
                    "Allow skipping symlinks and special files",
                    self.allow_skipped,
                    !locked,
                    cx.listener(|this, _, _, cx| {
                        this.allow_skipped = !this.allow_skipped;
                        this.clear_validation();
                        cx.notify();
                    }),
                ))
            })
    }

    fn activity(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, detail, color, progress) = match &self.state {
            State::Ready => (
                "Ready",
                "Select a source and target to run preflight.".into(),
                MUTED,
                0.,
            ),
            State::Loading => ("Finding filesystems", "".into(), MUTED, 0.08),
            State::Running { commit, stage } => (
                stage.label(self.partition_selected() || self.image.is_none()),
                if *commit {
                    "Progress by conversion stage".into()
                } else {
                    "Preflight · source stays unchanged".into()
                },
                ACCENT,
                stage.position(),
            ),
            State::Checked => (
                "Preflight passed",
                "Review the log and confirm when ready.".into(),
                GOOD,
                1.,
            ),
            State::Complete(path) => ("Conversion complete", display(path), GOOD, 1.),
            State::Recovered(path) => ("Recovery finished", display(path), GOOD, 1.),
            State::Failed(error) => (
                "Could not continue",
                format!("{}  ·  {}", error.code, error.message),
                ERROR,
                0.,
            ),
        };
        card()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(section_title("Activity"))
                    .child(button(
                        "copy-log",
                        "Copy log",
                        false,
                        !self.log.is_empty() || matches!(self.state, State::Failed(_)),
                        cx.listener(|this, _, _, cx| {
                            let mut log = this.log.iter().cloned().collect::<Vec<_>>().join("\n");
                            if let State::Failed(error) = &this.state {
                                log.push_str(&format!("\n{} {}", error.code, error.message));
                            }
                            cx.write_to_clipboard(ClipboardItem::new_string(log));
                        }),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_color(rgb(color)).text_sm().child(title))
                    .child(
                        div().h(px(6.)).rounded_full().bg(rgb(BORDER)).child(
                            div()
                                .h_full()
                                .w(gpui::relative(progress))
                                .rounded_full()
                                .bg(rgb(color)),
                        ),
                    )
                    .child(div().text_sm().text_color(rgb(MUTED)).child(detail)),
            )
            .child(
                div()
                    .id("logs")
                    .flex_1()
                    .min_h(px(85.))
                    .overflow_y_scroll()
                    .rounded_md()
                    .bg(rgb(BG))
                    .p_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .when(self.log.is_empty(), |panel| {
                                panel.child("Conversion details appear here.")
                            })
                            .children(self.log.iter().rev().map(|line| div().child(line.clone()))),
                    ),
            )
    }

    fn actions(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(partition) = &self.pending_recovery {
            return div()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .text_sm()
                        .text_color(rgb(WARN))
                        .child(format!(
                            "Recover {}? This may resume an interrupted merge.",
                            partition.path.display()
                        )),
                )
                .child(button(
                    "cancel-recovery",
                    "Back",
                    false,
                    true,
                    cx.listener(|this, _, _, cx| {
                        this.pending_recovery = None;
                        cx.notify();
                    }),
                ))
                .child(button(
                    "confirm-recovery",
                    "Recover partition",
                    true,
                    true,
                    cx.listener(|this, _, _, cx| {
                        this.start_recovery(cx);
                    }),
                ))
                .into_any_element();
        }
        if self.confirm {
            let prompt = if self.partition_selected() {
                format!(
                    "Convert {} to {} in place?",
                    self.image.as_ref().unwrap().path.display(),
                    self.target.unwrap(),
                )
            } else if self.new_output() {
                "Create the verified output image?".into()
            } else {
                "Replace the selected image after verification?".into()
            };
            return div()
                .flex()
                .items_center()
                .gap_3()
                .justify_between()
                .child(div().flex_1().text_sm().text_color(rgb(WARN)).child(prompt))
                .child(button(
                    "cancel",
                    "Back",
                    false,
                    true,
                    cx.listener(|this, _, _, cx| {
                        this.confirm = false;
                        cx.notify();
                    }),
                ))
                .child(button(
                    "confirm",
                    "Confirm conversion",
                    true,
                    true,
                    cx.listener(|this, _, _, cx| this.start(true, cx)),
                ))
                .into_any_element();
        }

        let can_check = !self.controls_locked()
            && !matches!(self.state, State::Complete(_))
            && self.image.is_some()
            && self.target.is_some()
            && (!self.new_output() || self.output.is_some());
        let can_convert = !self.controls_locked() && matches!(self.state, State::Checked);
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child("Offline partitions and images"),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(button(
                        "preflight",
                        "Run preflight",
                        false,
                        can_check,
                        cx.listener(|this, _, _, cx| this.start(false, cx)),
                    ))
                    .child(button(
                        "convert",
                        "Review conversion",
                        true,
                        can_convert,
                        cx.listener(|this, _, _, cx| {
                            if matches!(this.state, State::Checked) {
                                this.confirm = true;
                                cx.notify();
                            }
                        }),
                    )),
            )
            .into_any_element()
    }
}

impl Render for Converter {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selection = self.selection(cx);
        let activity = self.activity(cx);
        let actions = self.actions(cx);
        div()
            .id("converter")
            .track_focus(&self.focus)
            .on_action(cx.listener(|_, _: &NextControl, window, _| window.focus_next()))
            .on_action(cx.listener(|_, _: &PreviousControl, window, _| window.focus_prev()))
            .on_drop(cx.listener(|this, files: &ExternalPaths, _, cx| {
                if !this.controls_locked() {
                    if let [path] = files.paths() {
                        this.state = State::Loading;
                        Self::load_image(path.clone(), cx);
                        cx.notify();
                    }
                }
            }))
            .size_full()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .p_6()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .w(px(36.))
                            .h(px(36.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(rgb(0x1e453e))
                            .rounded_lg()
                            .text_color(rgb(ACCENT))
                            .child("⇄"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(div().text_xl().child("fsconverter"))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(MUTED))
                                    .child("Filesystem conversion"),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .gap_4()
                    .child(
                        div()
                            .id("selection")
                            .flex_1()
                            .min_w_0()
                            .overflow_y_scroll()
                            .child(selection),
                    )
                    .child(div().flex_1().min_w_0().flex().flex_col().child(activity)),
            )
            .child(actions)
    }
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

fn card() -> gpui::Div {
    div()
        .min_w_0()
        .flex_1()
        .flex()
        .flex_col()
        .gap_3()
        .p_4()
        .rounded_lg()
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(CARD))
}

fn section_title(text: &'static str) -> impl IntoElement {
    div()
        .text_sm()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(text)
}

fn button(
    id: &'static str,
    label: &'static str,
    primary: bool,
    enabled: bool,
    click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let (background, foreground) = if !enabled {
        (0x202f40, 0x8193a9)
    } else if primary {
        (ACCENT, 0x0b2320)
    } else {
        (0x24374d, TEXT)
    };
    let button = div()
        .id(id)
        .rounded_md()
        .px_3()
        .py_2()
        .flex()
        .items_center()
        .justify_center()
        .text_sm()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .bg(rgb(background))
        .text_color(rgb(foreground))
        .child(SharedString::from(label));
    if enabled {
        button
            .tab_index(0)
            .focus(|style| style.border_1().border_color(rgb(ACCENT)))
            .cursor_pointer()
            .hover(move |button| button.bg(rgb(if primary { 0xa0f4d7 } else { 0x324e6c })))
            .on_click(click)
            .into_any_element()
    } else {
        button.into_any_element()
    }
}

fn toggle(
    id: &'static str,
    label: &'static str,
    selected: bool,
    enabled: bool,
    click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let element = div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .text_sm()
        .text_color(rgb(if enabled { TEXT } else { MUTED }))
        .child(
            div()
                .size(px(16.))
                .rounded_sm()
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .border_color(rgb(if selected { ACCENT } else { MUTED }))
                .bg(rgb(if selected { ACCENT } else { CARD }))
                .text_xs()
                .text_color(rgb(BG))
                .child(if selected { "✓" } else { "" }),
        )
        .child(label);
    if enabled {
        element
            .tab_index(0)
            .focus(|style| style.text_color(rgb(ACCENT)))
            .cursor_pointer()
            .on_click(click)
            .into_any_element()
    } else {
        element.into_any_element()
    }
}
