mod layout;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Duration;

use ext4_to_ntfs::adapters::Filesystem;
use gpui::{AppContext, Context, FocusHandle, PathPromptOptions, Window};

use crate::job::{self, Event, Failure, Job, Stage};
use crate::partitions::{self, Entry};

#[derive(Default)]
enum State {
    #[default]
    Ready,
    Loading,
    Running {
        commit: bool,
        stage: Stage,
    },
    Checked,
    Complete(PathBuf),
    Recovered(PathBuf),
    Failed(Failure),
}

gpui::actions!(converter, [NextControl, PreviousControl]);

pub struct Converter {
    focus: FocusHandle,
    partition: Option<Entry>,
    target: Option<Filesystem>,
    allow_loss: bool,
    verify_contents: bool,
    btrfs_max_speed: bool,
    allow_rewriting: bool,
    force_unmount: bool,
    ntfs_mapping: Option<PathBuf>,
    choosing_mapping: bool,
    advanced: bool,
    show_logs: bool,
    work: Option<(u64, u64, String)>,
    state: State,
    confirm: bool,
    partitions: Option<Vec<Entry>>,
    scan_generation: u64,
    scanning: bool,
    scan_message: String,
    pending_recovery: Option<Entry>,
    log: VecDeque<String>,
}

impl Converter {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, initial: Option<PathBuf>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus);
        let mut view = Self {
            focus,
            partition: None,
            target: None,
            allow_loss: true,
            verify_contents: true,
            btrfs_max_speed: false,
            allow_rewriting: true,
            force_unmount: true,
            ntfs_mapping: None,
            choosing_mapping: false,
            advanced: false,
            show_logs: false,
            work: None,
            state: State::Loading,
            confirm: false,
            partitions: None,
            scan_generation: 0,
            scanning: false,
            scan_message: "Looking for drives…".into(),
            pending_recovery: None,
            log: VecDeque::new(),
        };
        view.load_partitions(initial, cx);
        Self::watch_devices(cx);
        view
    }

    pub fn is_running(&self) -> bool {
        matches!(self.state, State::Running { .. })
    }

    fn controls_locked(&self) -> bool {
        self.is_running()
            || matches!(self.state, State::Loading)
            || self.choosing_mapping
            || self.confirm
            || self.pending_recovery.is_some()
    }

    fn maximum_speed_enabled(&self) -> bool {
        self.btrfs_max_speed && self.target == Some(Filesystem::Btrfs)
    }

    fn content_verification_enabled(&self) -> bool {
        self.verify_contents && !self.maximum_speed_enabled()
    }

    fn clear_validation(&mut self) {
        self.state = State::Ready;
        self.confirm = false;
        self.log.clear();
    }

    fn select_source(&mut self, partition: Entry) {
        self.clear_validation();
        self.partition = Some(partition);
        self.target = None;
        self.allow_loss = true;
        self.verify_contents = true;
        self.btrfs_max_speed = false;
        self.allow_rewriting = true;
        self.force_unmount = true;
        self.ntfs_mapping = None;
    }

    fn refresh_partitions(&mut self, cx: &mut Context<Self>) {
        if self.controls_locked() {
            return;
        }
        self.load_partitions(None, cx);
        cx.notify();
    }

    fn watch_devices(cx: &mut Context<Self>) {
        let timer = cx.background_executor().clone();
        cx.spawn(async move |this, cx| loop {
            timer.timer(Duration::from_secs(3)).await;
            if this
                .update(cx, |this, cx| {
                    if !this.controls_locked() && !this.scanning {
                        this.load_partitions(None, cx);
                    }
                })
                .is_err()
            {
                break;
            }
        })
        .detach();
    }

    fn load_partitions(&mut self, initial: Option<PathBuf>, cx: &mut Context<Self>) {
        self.scan_generation = self.scan_generation.wrapping_add(1);
        let generation = self.scan_generation;
        self.scanning = true;
        let task = cx.background_spawn(async move {
            let initial = initial.map(|path| path.canonicalize()).transpose()?;
            Ok::<_, std::io::Error>((partitions::list()?, initial))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.scan_generation != generation || this.is_running() {
                    return;
                }
                this.scanning = false;
                match result {
                    Ok((devices, initial)) => {
                        let changed = this.partitions.as_ref() != Some(&devices);
                        if let Some(path) = initial {
                            if let Some(device) = devices.iter().find(|entry| {
                                entry.path == path && entry.selectable()
                            }) {
                                this.select_source(device.clone());
                            } else {
                                this.state = State::Failed(Failure {
                                    code: "FS-INPUT".into(),
                                    message: "This drive is unavailable or unsupported. Choose a listed data partition.".into(),
                                });
                            }
                        } else if let Some(selected) = &this.partition {
                            let updated = devices.iter().find(|entry| {
                                entry.path == selected.path
                                    && entry.uuid == selected.uuid
                                    && entry.selectable()
                            });
                            if let Some(updated) = updated {
                                if selected.filesystem != updated.filesystem
                                    || selected.bytes != updated.bytes
                                {
                                    this.target = None;
                                    this.clear_validation();
                                }
                                this.partition = Some(updated.clone());
                            } else {
                                this.partition = None;
                                this.target = None;
                                this.confirm = false;
                                this.state = State::Ready;
                                this.scan_message = "The selected drive was removed or changed.".into();
                            }
                        }
                        if matches!(this.state, State::Loading) {
                            this.state = State::Ready;
                        }
                        if changed || this.scan_message == "Looking for drives…" {
                            let available = devices.iter().filter(|device| device.selectable()).count();
                            this.scan_message = format!("{} detected, {available} available", devices.len());
                        }
                        this.partitions = Some(devices);
                    }
                    Err(err) => {
                        this.scan_message = format!("Scan failed: {err}");
                        if matches!(this.state, State::Loading) {
                            this.state = State::Failed(Failure::from_error(err));
                        }
                    }
                }
                cx.notify();
            });
        }).detach();
    }

    fn choose_ntfs_mapping(&mut self, cx: &mut Context<Self>) {
        if self.controls_locked() {
            return;
        }
        self.choosing_mapping = true;
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose an NTFS SID mapping file".into()),
        });
        cx.spawn(async move |this, cx| {
            let result = selection.await;
            let _ = this.update(cx, |this, cx| {
                this.choosing_mapping = false;
                match result {
                    Ok(Ok(Some(mut paths))) => {
                        this.ntfs_mapping = paths.pop();
                        this.allow_loss = true;
                        this.clear_validation();
                    }
                    Ok(Ok(None)) => {}
                    _ => {
                        this.state = State::Failed(Failure {
                            code: "FS-PICKER".into(),
                            message: "The desktop file picker could not open.".into(),
                        })
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn start_recovery(&mut self, cx: &mut Context<Self>) {
        if let Some(partition) = self.pending_recovery.take() {
            let path = partition.path;
            let receiver = job::start_recovery(path.clone(), partition.uuid);
            self.partition = None;
            self.target = None;
            self.ntfs_mapping = None;
            self.monitor(receiver, Some(State::Recovered(path)), cx);
        }
    }

    fn start(&mut self, commit: bool, cx: &mut Context<Self>) {
        if self.is_running() {
            return;
        }
        let (Some(partition), Some(target)) = (self.partition.clone(), self.target) else {
            return;
        };
        let path = partition.path.clone();
        let receiver = job::start(Job {
            partition,
            target,
            allow_loss: self.allow_loss,
            verify_contents: self.content_verification_enabled(),
            btrfs_data_checksums: !self.maximum_speed_enabled(),
            allow_rewriting: self.allow_rewriting,
            free_block: true,
            auto_prepare: true,
            force_unmount: self.force_unmount,
            ntfs_mapping: self.ntfs_mapping.clone(),
            commit,
        });
        self.monitor(receiver, commit.then_some(State::Complete(path)), cx);
    }

    fn monitor(
        &mut self,
        receiver: std::sync::mpsc::Receiver<Event>,
        mut success: Option<State>,
        cx: &mut Context<Self>,
    ) {
        self.confirm = false;
        self.scan_generation = self.scan_generation.wrapping_add(1);
        self.scanning = false;
        self.log.clear();
        self.show_logs = true;
        self.work = None;
        self.state = State::Running {
            commit: success.is_some(),
            stage: Stage::Check,
        };
        let timer = cx.background_executor().clone();
        cx.spawn(async move |this, cx| loop {
            let mut events: Vec<_> = receiver.try_iter().collect();
            if events.is_empty() {
                match receiver.try_recv() {
                    Ok(event) => events.push(event),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        events.push(Event::Finished(Err(Failure {
                            code: "FS-WORKER".into(),
                            message: "The worker disconnected without reporting a result.".into(),
                        })))
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                }
            }
            if !events.is_empty() {
                let done = events
                    .iter()
                    .any(|event| matches!(event, Event::Finished(_)));
                if this
                    .update(cx, |this, cx| {
                        for event in events {
                            match event {
                                Event::Work {
                                    done,
                                    total,
                                    description,
                                } => {
                                    this.work = Some((done, total, description.clone()));
                                    if this.log.len() == 5000 {
                                        this.log.pop_front();
                                    }
                                    this.log.push_back(format!(
                                        "{description}: {done}/{total} ({}%)",
                                        done.saturating_mul(100) / total
                                    ));
                                }
                                Event::Progress(next) => {
                                    this.work = None;
                                    if let State::Running { stage, .. } = &mut this.state {
                                        *stage = (*stage).max(next);
                                    }
                                }
                                Event::Log(line) => {
                                    if this.log.len() == 5000 {
                                        this.log.pop_front();
                                    }
                                    this.log.push_back(line.chars().take(4_000).collect());
                                }
                                Event::Finished(Ok(())) => {
                                    this.state = success.take().unwrap_or(State::Checked);
                                    if matches!(
                                        this.state,
                                        State::Complete(_) | State::Recovered(_)
                                    ) {
                                        this.partition = None;
                                        this.target = None;
                                        this.ntfs_mapping = None;
                                        this.partitions = None;
                                        this.reload_after_write(cx);
                                    }
                                }
                                Event::Finished(Err(error)) => this.state = State::Failed(error),
                            }
                        }
                        cx.notify();
                    })
                    .is_err()
                    || done
                {
                    break;
                }
            }
            timer.timer(Duration::from_millis(100)).await;
        })
        .detach();
        cx.notify();
    }

    fn reload_after_write(&mut self, cx: &mut Context<Self>) {
        self.load_partitions(None, cx);
    }
}
