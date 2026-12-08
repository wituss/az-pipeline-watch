use anyhow::{Context, Result};
use crossterm::{
    cursor::MoveToColumn,
    queue,
    terminal::{Clear, ClearType},
};
use std::{
    io::{IsTerminal, Write},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

const MESSAGE: &str = "Loading metadata pipeline...";
const FRAME_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) struct Spinner {
    started: Instant,
}

impl Spinner {
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
        }
    }

    pub(crate) fn text(&self) -> String {
        let frame = (self.started.elapsed().as_millis() / FRAME_INTERVAL.as_millis()) % 4;
        let marker = ['|', '/', '-', '\\'][frame as usize];
        format!("{MESSAGE} {marker}")
    }
}

pub(crate) struct LoadingLine {
    spinner: Spinner,
    animated: bool,
    active: bool,
}

impl LoadingLine {
    pub(crate) fn start() -> Result<Self> {
        let mut line = Self {
            spinner: Spinner::new(),
            animated: std::io::stdout().is_terminal(),
            active: true,
        };
        if line.animated {
            line.tick()?;
        } else {
            let mut output = std::io::stdout().lock();
            writeln!(output, "{MESSAGE}")?;
            output.flush()?;
        }
        Ok(line)
    }

    pub(crate) fn tick(&mut self) -> Result<()> {
        if self.animated && self.active {
            let mut output = std::io::stdout().lock();
            queue!(output, MoveToColumn(0), Clear(ClearType::CurrentLine))?;
            write!(output, "{}", self.spinner.text())?;
            output.flush()?;
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self) -> Result<()> {
        if self.active {
            self.active = false;
            if self.animated {
                let mut output = std::io::stdout().lock();
                queue!(output, MoveToColumn(0), Clear(ClearType::CurrentLine))?;
                output.flush()?;
            }
        }
        Ok(())
    }
}

impl Drop for LoadingLine {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            eprintln!("Warning: could not clear loading indicator: {error:#}");
        }
    }
}

pub(crate) fn with_loading<T>(operation: impl FnOnce() -> Result<T>) -> Result<T> {
    let mut line = LoadingLine::start()?;
    if !line.animated {
        return operation();
    }
    thread::scope(|scope| {
        let (stop, receiver) = mpsc::channel::<()>();
        let renderer = scope.spawn(move || -> Result<()> {
            loop {
                match receiver.recv_timeout(FRAME_INTERVAL) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => return line.finish(),
                    Err(RecvTimeoutError::Timeout) => line.tick()?,
                }
            }
        });
        let result = operation();
        drop(stop);
        let rendered = renderer
            .join()
            .map_err(|_| anyhow::anyhow!("Loading renderer panicked"))
            .and_then(|result| result);
        finish_loading(result, rendered)
    })
}

pub(crate) fn finish_loading<T>(result: Result<T>, rendered: Result<()>) -> Result<T> {
    match result {
        Err(error) => match rendered {
            Ok(()) => Err(error),
            Err(render_error) => {
                Err(error.context(format!("Loading indicator also failed: {render_error:#}")))
            }
        },
        Ok(value) => {
            rendered.context("Cannot render loading indicator")?;
            Ok(value)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendering_failure_does_not_discard_operation_error() {
        let error = finish_loading::<()>(
            Err(anyhow::anyhow!("Azure read failed")),
            Err(anyhow::anyhow!("stdout failed")),
        )
        .unwrap_err();
        assert_eq!(error.root_cause().to_string(), "Azure read failed");
        assert!(format!("{error:#}").contains("stdout failed"));
        assert!(finish_loading(Ok(()), Err(anyhow::anyhow!("stdout failed"))).is_err());
    }
}
