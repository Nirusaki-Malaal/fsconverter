#![forbid(unsafe_code)]

mod job;
mod partitions;
mod view;

use std::path::PathBuf;
use std::process::ExitCode;

use gpui::{
    px, size, App, AppContext, Application, Bounds, KeyBinding, WindowBounds, WindowOptions,
};
use view::Converter;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    if first.as_deref().is_some_and(|arg| arg == "--worker") {
        return match job::worker(args.collect()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                let failure = job::Failure::from_error(error);
                eprintln!(
                    "FSCONVERTER_ERROR {} {}",
                    failure.code,
                    failure.message.replace('\n', " ")
                );
                ExitCode::FAILURE
            }
        };
    }
    if first
        .as_deref()
        .is_some_and(|arg| arg == "--list-partitions")
        && args.len() == 0
    {
        return match partitions::diagnostics() {
            Ok(report) => {
                println!("{report}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("FS-DETECT {err}");
                ExitCode::FAILURE
            }
        };
    }
    let initial = match (first.as_deref(), args.next(), args.next()) {
        (None, None, None) => None,
        (Some(flag), Some(path), None) if flag == "--partition" => Some(PathBuf::from(path)),
        _ => {
            eprintln!("Usage: fsconverter-gui [--partition PATH]");
            return ExitCode::FAILURE;
        }
    };

    Application::new().run(move |cx: &mut App| {
        cx.bind_keys([
            KeyBinding::new("tab", view::NextControl, None),
            KeyBinding::new("shift-tab", view::PreviousControl, None),
        ]);
        cx.on_window_closed(|cx| {
            // Leave the platform close callback before tearing down its client.
            cx.defer(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            });
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(1120.), px(820.)), cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(900.), px(650.))),
                ..Default::default()
            },
            |window, cx| {
                window.set_window_title("fsconverter");
                let entity = cx.new(|cx| Converter::new(window, cx, initial));
                let handle = entity.downgrade();
                window.on_window_should_close(cx, move |_, cx| {
                    handle
                        .upgrade()
                        .is_none_or(|entity| !entity.read(cx).is_running())
                });
                entity
            },
        );
        match opened {
            Ok(_) => cx.activate(true),
            Err(error) => {
                eprintln!("FS-WINDOW {error}");
                cx.quit();
            }
        }
    });
    ExitCode::SUCCESS
}
