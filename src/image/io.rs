use std::io;
use std::process::{Command, Output};

pub fn run_tool(command: &mut Command) -> io::Result<()> {
    crate::engine::progress::command(command);
    let name = command.get_program().to_string_lossy().into_owned();
    let status = command
        .status()
        .map_err(|err| io::Error::new(err.kind(), format!("could not run {name}: {err}")))?;
    if !status.success() {
        return Err(io::Error::other(format!("{name} failed ({status})")));
    }
    Ok(())
}

pub fn capture(command: &mut Command) -> io::Result<Output> {
    crate::engine::progress::command(command);
    let result = command.env("LC_ALL", "C").output().map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("could not run {:?}: {err}", command.get_program()),
        )
    })?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "{:?} failed ({}) {}",
            command.get_program(),
            result.status,
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    Ok(result)
}
