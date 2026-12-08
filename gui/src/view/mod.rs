mod layout;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ext4_to_ntfs::adapters::Filesystem;
use gpui::{AppContext, Context, FocusHandle, PathPromptOptions, Window};

use crate::job::{self, Event, Failure, Image, Job, Stage};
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
    image: Option<Image>,
    target: Option<Filesystem>,
    output: Option<PathBuf>,
    allow_loss: bool,
    allow_skipped: bool,
    admin: bool,
    state: State,
    confirm: bool,
    dialog_open: bool,
    partitions: Option<Vec<Entry>>,
    pending_recovery: Option<Entry>,
    log: VecDeque<String>,
}

impl Converter {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, initial: Option<PathBuf>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus);
        let state = if let Some(path) = initial {
            Self::load_image(path, cx);
            State::Loading
        } else {
            State::Ready
        };
        Self {
            focus,
            image: None,
            target: None,
            output: None,
            allow_loss: false,
            allow_skipped: false,
            admin: false,
            state,
            confirm: false,
            dialog_open: false,
            partitions: None,
            pending_recovery: None,
            log: VecDeque::new(),
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self.state, State::Running { .. })
    }

    fn controls_locked(&self) -> bool {
        self.is_running()
            || matches!(self.state, State::Loading)
            || self.dialog_open
            || self.confirm
            || self.pending_recovery.is_some()
    }

    fn clear_validation(&mut self) {
        self.state = State::Ready;
        self.confirm = false;
        self.log.clear();
    }

    fn load_image(path: PathBuf, cx: &mut Context<Self>) {
        let task =
            cx.background_spawn(async move { Image::read(&path).map_err(Failure::from_error) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.clear_validation();
                match result {
                    Ok(image) => this.select_source(image),
                    Err(error) => {
                        this.image = None;
                        this.target = None;
                        this.output = None;
                        this.state = State::Failed(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_source(&mut self, image: Image) {
        self.clear_validation();
        self.admin = image.partition;
        self.image = Some(image);
        self.target = None;
        self.output = None;
        self.allow_loss = false;
        self.allow_skipped = false;
        self.partitions = None;
    }

    fn browse_partitions(&mut self, cx: &mut Context<Self>) {
        if self.controls_locked() {
            return;
        }
        if self.partitions.take().is_some() {
            cx.notify();
            return;
        }
        self.state = State::Loading;
        let task = cx.background_spawn(async { partitions::list().map_err(Failure::from_error) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(devices) => {
                        this.partitions = Some(devices);
                        this.state = State::Ready;
                    }
                    Err(err) => this.state = State::Failed(err),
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
            self.partitions = None;
            self.image = None;
            self.target = None;
            self.output = None;
            self.monitor(receiver, Some(State::Recovered(path)), cx);
        }
    }

    fn browse_image(&mut self, cx: &mut Context<Self>) {
        if self.controls_locked() {
            return;
        }
        self.dialog_open = true;
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose filesystem image".into()),
        });
        cx.spawn(async move |this, cx| {
            let selected = prompt.await;
            let _ = this.update(cx, |this, cx| {
                this.dialog_open = false;
                match selected {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            this.state = State::Loading;
                            Self::load_image(path, cx);
                        }
                    }
                    Ok(Ok(None)) => {}
                    _ => this.state = State::Failed(Failure {
                        code: "FS-PICKER".into(), message: "The desktop file chooser could not open. Check the desktop portal service.".into(),
                    }),
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    fn browse_output(&mut self, cx: &mut Context<Self>) {
        if self.controls_locked() {
            return;
        }
        let Some(image) = &self.image else { return };
        let directory = image.path.parent().unwrap_or(Path::new("/"));
        self.dialog_open = true;
        let prompt = cx.prompt_for_new_path(directory, Some("converted.ext4.img"));
        cx.spawn(async move |this, cx| {
            let selected = prompt.await;
            let _ = this.update(cx, |this, cx| {
                this.dialog_open = false;
                match selected {
                    Ok(Ok(Some(path))) => {
                        this.output = Some(path);
                        this.clear_validation();
                    }
                    Ok(Ok(None)) => {}
                    _ => {
                        this.state = State::Failed(Failure {
                            code: "FS-PICKER".into(),
                            message: "The desktop save dialog could not open.".into(),
                        })
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn new_output(&self) -> bool {
        self.image
            .as_ref()
            .zip(self.target)
            .is_some_and(|(img, target)| job::creates_image(img, target))
    }

    fn partition_selected(&self) -> bool {
        self.image.as_ref().is_some_and(|image| image.partition)
    }

    fn start(&mut self, commit: bool, cx: &mut Context<Self>) {
        if self.is_running() || (commit && !matches!(self.state, State::Checked)) {
            return;
        }
        let (Some(image), Some(target)) = (self.image.clone(), self.target) else {
            return;
        };
        if self.new_output() && self.output.is_none() {
            return;
        }
        let output = self.output.clone().unwrap_or_else(|| image.path.clone());
        let receiver = job::start(Job {
            image,
            target,
            output: self.output.clone(),
            allow_skipped: self.allow_skipped,
            allow_loss: self.allow_loss,
            admin: self.admin,
            commit,
        });
        self.monitor(receiver, commit.then_some(State::Complete(output)), cx);
    }

    fn monitor(
        &mut self,
        receiver: std::sync::mpsc::Receiver<Event>,
        mut success: Option<State>,
        cx: &mut Context<Self>,
    ) {
        self.confirm = false;
        self.log.clear();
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
                                Event::Progress(next) => {
                                    if let State::Running { stage, .. } = &mut this.state {
                                        *stage = (*stage).max(next);
                                    }
                                }
                                Event::Log(line) => {
                                    if this.log.len() == 300 {
                                        this.log.pop_front();
                                    }
                                    this.log.push_back(line.chars().take(4_000).collect());
                                }
                                Event::Finished(Ok(())) => {
                                    this.state = success.take().unwrap_or(State::Checked);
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
}
