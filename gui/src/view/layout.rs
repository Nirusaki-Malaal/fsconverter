use std::path::Path;

use ext4_to_ntfs::adapters::Filesystem;
use gpui::prelude::FluentBuilder;
use gpui::{
    div, px, rgb, AnyElement, ClipboardItem, Context, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, StyledImage, Window,
};

use super::{Converter, NextControl, PreviousControl, Stage, State};

const TEXT: u32 = 0xf3f3f3;
const MUTED: u32 = 0x969696;
const BG: u32 = 0x000000;
const CARD: u32 = 0x101010;
const BORDER: u32 = 0x2b2b2b;
const ACCENT: u32 = 0xececec;
const GOOD: u32 = 0x81c995;
const WARN: u32 = 0xe6b76a;
const ERROR: u32 = 0xf28b82;

impl Converter {
    fn drive_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locked = self.controls_locked();
        div()
            .flex()
            .flex_col()
            .size_full()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Drives"),
                    )
                    .child(button(
                        "refresh-partitions",
                        if self.scanning {
                            "Scanning…"
                        } else {
                            "Refresh"
                        },
                        false,
                        !locked && !self.scanning,
                        cx.listener(|this, _, _, cx| this.refresh_partitions(cx)),
                    )),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child(self.scan_message.clone()),
            )
            .child(
                div()
                    .id("drive-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(
                        self.partitions.as_ref().is_some_and(|devices| {
                            !devices.iter().any(|device| self.advanced || !device.system)
                        }),
                        |list| {
                            list.child(div().p_4().text_sm().text_color(rgb(MUTED)).child(
                                "No data partitions available. Connect a drive to get started.",
                            ))
                        },
                    )
                    .children(
                        self.partitions
                            .iter()
                            .flatten()
                            .filter(|device| self.advanced || !device.system)
                            .map(|device| {
                                let selected = self.partition.as_ref().is_some_and(|entry| {
                                    entry.path == device.path && entry.uuid == device.uuid
                                });
                                let selection = device.clone();
                                let recovery = device.clone();
                                let filesystem = device
                                    .filesystem
                                    .map_or("Unknown".into(), |fs| fs.to_string());
                                let transport = if device.transport == "usb" {
                                    "USB drive"
                                } else {
                                    "Internal drive"
                                };
                                let mut row = div()
                                    .id(SharedString::from(device.path.display().to_string()))
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .p_4()
                                    .rounded_lg()
                                    .border_1()
                                    .border_color(rgb(if selected { ACCENT } else { BORDER }))
                                    .bg(rgb(if selected { 0x1d1d1d } else { CARD }))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_sm()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(rgb(if device.selectable() {
                                                        TEXT
                                                    } else {
                                                        MUTED
                                                    }))
                                                    .child(device.title()),
                                            )
                                            .child(
                                                div()
                                                    .flex_none()
                                                    .text_xs()
                                                    .text_color(rgb(MUTED))
                                                    .child(capacity(device.bytes)),
                                            ),
                                    )
                                    .child(div().text_xs().text_color(rgb(MUTED)).child(format!(
                                        "{}  /  {filesystem}",
                                        device.path.display()
                                    )))
                                    .child(div().text_xs().text_color(rgb(MUTED)).child(format!(
                                        "{transport}{}",
                                        if device.mounted { "  /  Mounted" } else { "" }
                                    )))
                                    .when(!device.model.is_empty(), |row| {
                                        row.child(
                                            div()
                                                .truncate()
                                                .text_xs()
                                                .text_color(rgb(MUTED))
                                                .child(device.model.clone()),
                                        )
                                    })
                                    .when_some(device.blocked_reason.clone(), |row, reason| {
                                        row.child(
                                            div().text_xs().text_color(rgb(MUTED)).child(reason),
                                        )
                                    });
                                if device.selectable() && !locked {
                                    row = row
                                        .tab_index(0)
                                        .cursor_pointer()
                                        .hover(|style| style.bg(rgb(0x242424)))
                                        .focus(|style| style.border_color(rgb(ACCENT)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select_source(selection.clone());
                                            cx.notify();
                                        }));
                                }
                                row.when(
                                    !device.mounted
                                        && !device.system
                                        && device.table == "gpt"
                                        && !device.uuid.is_empty(),
                                    |row| {
                                        row.child(div().flex().justify_end().child(button(
                                            "recover",
                                            "Recover…",
                                            false,
                                            !locked,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.pending_recovery = Some(recovery.clone());
                                                cx.notify();
                                            }),
                                        )))
                                    },
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child("Auto-detect is on. Drives update as you connect them."),
            )
    }

    fn conversion(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let locked = self.controls_locked();
        let form = div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .text_2xl()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("Convert filesystem"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child("Choose a drive, choose a format. Preparation runs automatically."),
            )
            .child(
                div()
                    .rounded_lg()
                    .bg(rgb(CARD))
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child("Selected drive"),
                    )
                    .child(
                        div()
                            .text_lg()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(
                                self.partition
                                    .as_ref()
                                    .map(|entry| entry.title())
                                    .unwrap_or_else(|| "Choose a drive on the left".into()),
                            ),
                    )
                    .when_some(self.partition.as_ref(), |summary, device| {
                        summary.child(div().text_sm().text_color(rgb(MUTED)).child(format!(
                            "{}  /  {}  /  {}",
                            device.path.display(),
                            capacity(device.bytes),
                            device.filesystem.unwrap()
                        )))
                    }),
            )
            .child(
                div()
                    .pt_2()
                    .text_sm()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("Convert to"),
            )
            .child(
                div().flex().gap_3().children(
                    [
                        (Filesystem::Ext4, "ext4", "Linux filesystem"),
                        (Filesystem::Ntfs, "NTFS", "Windows filesystem"),
                        (Filesystem::Btrfs, "Btrfs", "Linux filesystem"),
                    ]
                    .into_iter()
                    .map(|(target, label, description)| {
                        let current = self
                            .partition
                            .as_ref()
                            .is_some_and(|entry| entry.filesystem == Some(target));
                        let enabled = !locked && self.partition.is_some() && !current;
                        let selected = self.target == Some(target);
                        let row = div()
                            .id(SharedString::from(format!("target-{label}")))
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_4()
                            .rounded_lg()
                            .border_1()
                            .border_color(rgb(if selected { ACCENT } else { BORDER }))
                            .bg(rgb(if selected { ACCENT } else { CARD }))
                            .text_color(rgb(if selected {
                                BG
                            } else if enabled {
                                TEXT
                            } else {
                                MUTED
                            }))
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(label),
                            )
                            .child(div().text_xs().child(if current {
                                "Current format"
                            } else {
                                description
                            }));
                        if enabled {
                            row.tab_index(0)
                                .cursor_pointer()
                                .focus(|style| style.border_color(rgb(ACCENT)))
                                .hover(move |style| {
                                    style.bg(rgb(if selected { 0xd8d8d8 } else { 0x222222 }))
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.target = Some(target);
                                    this.clear_validation();
                                    cx.notify();
                                }))
                                .into_any_element()
                        } else {
                            row.into_any_element()
                        }
                    }),
                ),
            );
        form.child(button("advanced", if self.advanced { "Hide advanced options" } else { "Advanced options" }, false, !locked, cx.listener(|this, _, _, cx| {
            this.advanced = !this.advanced; cx.notify();
        })))
        .when(self.advanced, |form| form
        .when(
            self.target.is_some()
                && self
                    .partition
                    .as_ref()
                    .is_some_and(|p| p.filesystem == Some(Filesystem::Ntfs)),
            |form| {
                let mut row = div().flex().gap_2().items_center().child(button(
                    "mapping",
                    "Choose SID map",
                    false,
                    !locked,
                    cx.listener(|this, _, _, cx| this.choose_ntfs_mapping(cx)),
                ));
                if let Some(path) = &self.ntfs_mapping {
                    let name = path
                        .file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                        .into_owned();
                    row = row
                        .child(div().min_w_0().truncate().text_sm().child(name))
                        .child(button(
                            "clear-mapping",
                            "Clear",
                            false,
                            !locked,
                            cx.listener(|this, _, _, cx| {
                                this.ntfs_mapping = None;
                                this.allow_loss = true;
                                this.clear_validation();
                                cx.notify();
                            }),
                        ));
                }
                form.child(row)
            },
        )
        .when(
            self.target.is_some()
                && self.partition.as_ref().is_some_and(|device| {
                    device.filesystem == Some(Filesystem::Ntfs)
                        || self.target == Some(Filesystem::Ntfs)
                }),
            |form| {
                let label = if self.target == Some(Filesystem::Ntfs) {
                    "Allow replacement of Linux ownership and permissions"
                } else if self.ntfs_mapping.is_some() && self.target == Some(Filesystem::Btrfs) {
                    "Allow POSIX ACL projection and replacement of creation and change times"
                } else if self.ntfs_mapping.is_some() {
                    "Allow projection of Windows permissions to POSIX ACLs"
                } else if self.target == Some(Filesystem::Btrfs) {
                    "Allow replacement of Windows ownership, ACLs, creation and change times"
                } else {
                    "Allow replacement of Windows ownership and ACLs"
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
            },
        )
        .child(toggle("force-unmount", "Unmount the selected partition automatically", self.force_unmount, !locked, cx.listener(|this, _, _, cx| {
            this.force_unmount = !this.force_unmount; this.clear_validation(); cx.notify();
        })))
        .when(self.partition.as_ref().is_some_and(|p|p.mounted) && self.force_unmount, |form| form.child(div().text_sm().text_color(rgb(WARN)).child("Preflight will unmount this partition. A checked force fallback is available; open files stop preparation.")))
        .when(self.target == Some(Filesystem::Btrfs), |form| form
            .child(toggle("btrfs-max-speed", "Maximum speed for Btrfs", self.btrfs_max_speed, !locked,
                cx.listener(|this, _, _, cx| { this.btrfs_max_speed = !this.btrfs_max_speed; this.clear_validation(); cx.notify(); })))
            .child(div().text_sm().text_color(rgb(MUTED)).child("Skips content verification and creates files without data checksums. Metadata checksums and recovery stay enabled.")))
        .child(toggle(
            "verify-contents",
            "Verify file contents (slower)",
            self.content_verification_enabled(),
            !locked && !self.maximum_speed_enabled(),
            cx.listener(|this, _, _, cx| {
                this.verify_contents = !this.verify_contents;
                this.clear_validation();
                cx.notify();
            }),
        ))
        .child(toggle(
            "allow-rewriting",
            "Allow rewriting incompatible data",
            self.allow_rewriting,
            !locked,
            cx.listener(|this, _, _, cx| {
                this.allow_rewriting = !this.allow_rewriting;
                this.clear_validation();
                cx.notify();
            }),
        ))
        .when(self.allow_rewriting, |form| {
            form.child(div().text_sm().text_color(rgb(WARN)).child(
                "Mixed mode supports resident NTFS files and reversible alternate streams. Existing stream blocks are reused; resident values need free clusters. Compressed data remains unsupported.",
            ))
        })
        .when(!self.content_verification_enabled(), |form| {
            form.child(div().text_sm().text_color(rgb(WARN)).child(
                "Fast mode skips full content comparisons. Data corruption may go undetected. Filesystem and block-location checks still run.",
            ))
        }))
    }

    fn activity(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, detail, color, progress) = match &self.state {
            State::Ready => (
                "Ready",
                "Select a drive and a target format to begin.".into(),
                MUTED,
                0.,
            ),
            State::Loading => ("Finding filesystems", "".into(), MUTED, 0.08),
            State::Running { commit, stage } => (
                stage.label(),
                self.work
                    .as_ref()
                    .map(|(done, total, label)| {
                        format!(
                            "{label}: {done}/{total} ({}%)",
                            done.saturating_mul(100) / total
                        )
                    })
                    .unwrap_or_else(|| {
                        if *commit {
                            "Preparing and converting automatically".into()
                        } else {
                            "Checking conversion without resizing".into()
                        }
                    }),
                ACCENT,
                self.work
                    .as_ref()
                    .map(|(done, total, description)| {
                        let start = match stage {
                            Stage::Check => 0.,
                            Stage::Prepare => 0.12,
                            Stage::Convert => 0.28,
                            Stage::Verify => 0.65,
                            Stage::Publish => {
                                if description.starts_with("Validating") {
                                    0.82
                                } else {
                                    0.90
                                }
                            }
                        };
                        let end = match stage {
                            Stage::Check => 0.12,
                            Stage::Prepare => 0.28,
                            Stage::Convert => 0.65,
                            Stage::Verify => 0.82,
                            Stage::Publish => {
                                if description.starts_with("Validating") {
                                    0.90
                                } else {
                                    0.99
                                }
                            }
                        };
                        start + (end - start) * (*done as f32 / *total as f32)
                    })
                    .unwrap_or_else(|| stage.position()),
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
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(section_title("Activity"))
                    .child(button(
                        "show-logs",
                        if self.show_logs {
                            "Hide details"
                        } else {
                            "Show verbose details"
                        },
                        false,
                        true,
                        cx.listener(|this, _, _, cx| {
                            this.show_logs = !this.show_logs;
                            cx.notify();
                        }),
                    ))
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
            .when(self.show_logs, |activity| {
                activity.child(
                    div()
                        .id("logs")
                        .flex_1()
                        .min_h(px(120.))
                        .max_h(px(280.))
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
                                .children(
                                    self.log.iter().rev().map(|line| div().child(line.clone())),
                                ),
                        ),
                )
            })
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
            let prompt = format!("Convert {} to {}? Filesystem metadata and permissions will be translated to supported equivalents.{}{}",
                self.partition.as_ref().unwrap().path.display(),self.target.unwrap(),
                if self.content_verification_enabled() { "" } else { " Full content verification is disabled." },
                if self.maximum_speed_enabled() { " Btrfs files will not have data checksums." } else { "" });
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
            && self.partition.is_some()
            && self.target.is_some();
        let can_convert = can_check;
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child("Your drive is checked before conversion begins."),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .when(self.advanced, |actions| {
                        actions.child(button(
                            "preflight",
                            "Run preflight",
                            false,
                            can_check,
                            cx.listener(|this, _, _, cx| this.start(false, cx)),
                        ))
                    })
                    .child(button(
                        "convert",
                        "Convert partition",
                        true,
                        can_convert,
                        cx.listener(|this, _, _, cx| {
                            this.confirm = true;
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element()
    }
}

impl Render for Converter {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let drives = self.drive_list(cx);
        let conversion = self.conversion(cx);
        let activity = self.activity(cx);
        let actions = self.actions(cx);
        div()
            .id("converter")
            .track_focus(&self.focus)
            .on_action(cx.listener(|_, _: &NextControl, window, _| window.focus_next()))
            .on_action(cx.listener(|_, _: &PreviousControl, window, _| window.focus_prev()))
            .size_full()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family("Noto Sans")
            .flex()
            .flex_col()
            .child(
                div()
                    .px_6()
                    .py_4()
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                gpui::img(logo())
                                    .w(px(40.))
                                    .h(px(40.))
                                    .object_fit(gpui::ObjectFit::Contain),
                            )
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("fsconverter"),
                            ),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(MUTED))
                            .child("In-place filesystem conversion"),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(
                        div()
                            .w(px(340.))
                            .flex_none()
                            .p_5()
                            .border_r_1()
                            .border_color(rgb(BORDER))
                            .child(drives),
                    )
                    .child(
                        div()
                            .id("workspace")
                            .flex_1()
                            .min_w_0()
                            .p_6()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_6()
                            .child(conversion)
                            .child(activity),
                    ),
            )
            .child(
                div()
                    .px_6()
                    .py_4()
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .child(actions),
            )
    }
}

fn capacity(bytes: u64) -> String {
    if bytes >= 1_000_000_000_000 {
        format!("{:.1} TB", bytes as f64 / 1_000_000_000_000.)
    } else if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1_000_000_000.)
    } else {
        format!("{:.0} MB", bytes as f64 / 1_000_000.)
    }
}

fn display(path: &Path) -> String {
    path.display().to_string()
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
        (0x161616, 0x626262)
    } else if primary {
        (ACCENT, BG)
    } else {
        (0x1b1b1b, TEXT)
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
            .hover(move |button| button.bg(rgb(if primary { 0xd8d8d8 } else { 0x2a2a2a })))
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

fn logo() -> std::sync::Arc<gpui::Image> {
    static LOGO: std::sync::OnceLock<std::sync::Arc<gpui::Image>> = std::sync::OnceLock::new();
    LOGO.get_or_init(|| {
        std::sync::Arc::new(gpui::Image::from_bytes(
            gpui::ImageFormat::Png,
            include_bytes!("../../assets/logo.png").to_vec(),
        ))
    })
    .clone()
}
