//! The last log lines, kept in memory for the admin page (Actions → Logs).
//!
//! A second `tracing_subscriber` fmt layer writes into [`LogBuffer`]; it formats each event
//! into one buffer and writes it in one call, so one write is one line.

use std::{
    collections::VecDeque,
    io,
    sync::{LazyLock, Mutex},
};

/// Lines kept; older ones are dropped.
pub(crate) const MAX_LINES: usize = 2000;

static LINES: LazyLock<Mutex<VecDeque<String>>> =
    LazyLock::new(|| Mutex::new(VecDeque::with_capacity(MAX_LINES)));

/// The kept lines, oldest first, as one text.
pub(crate) fn text() -> String {
    let lines = LINES.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = String::new();
    for line in lines.iter() {
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn push(buffer: &mut VecDeque<String>, cap: usize, text: &str) {
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        if buffer.len() == cap {
            buffer.pop_front();
        }
        buffer.push_back(line.to_string());
    }
}

/// `MakeWriter` for the in-memory layer.
#[derive(Clone, Copy, Default)]
pub(crate) struct LogBuffer;

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        let mut lines = LINES.lock().unwrap_or_else(|e| e.into_inner());
        push(&mut lines, MAX_LINES, &text);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        *self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_buffer_keeps_only_the_newest_lines() {
        let mut buffer = VecDeque::new();
        for i in 0..5 {
            push(&mut buffer, 3, &format!("line {i}\n"));
        }
        assert_eq!(buffer, ["line 2", "line 3", "line 4"]);
    }

    #[test]
    fn blank_lines_are_skipped_and_multi_line_writes_split() {
        let mut buffer = VecDeque::new();
        push(&mut buffer, 10, "a\n\n  \nb\n");
        assert_eq!(buffer, ["a", "b"]);
    }

    #[test]
    fn written_lines_show_in_the_text() {
        use std::io::Write;
        let mut writer = LogBuffer;
        writer.write_all(b"admin log test line\n").unwrap();
        assert!(text().contains("admin log test line\n"));
    }
}
