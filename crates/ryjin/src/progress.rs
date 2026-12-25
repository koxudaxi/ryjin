//! Live pytest-style progress renderer for streaming worker events.

use serde_json::Value;
use std::fmt::Write as _;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const ROW_WIDTH: usize = 64;
const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const MAX_LINE_COLS: usize = 79;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProgressMode {
    #[default]
    Auto,
    Always,
    Never,
}

impl ProgressMode {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.trim() {
            "auto" => Ok(Self::Auto),
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            other => anyhow::bail!("invalid --progress `{other}`: expected auto, always, or never"),
        }
    }

    pub fn is_enabled(self, llm: bool) -> bool {
        !llm && matches!(self, Self::Always)
            || (!llm
                && matches!(self, Self::Auto)
                && (std::io::stdout().is_terminal() || std::env::var_os("CI").is_some()))
    }
}

struct ProgressState {
    is_tty: bool,
    color: bool,
    quiet: bool,
    start_time: Instant,
    phase_label: &'static str,
    collected: bool,
    total: u64,
    workers: u64,
    done: u64,
    col: usize,
    row_buf: String,
    last_file: String,
    spinner_idx: usize,
    finished: bool,
}

impl ProgressState {
    fn new(is_tty: bool, color: bool, quiet: bool) -> Self {
        Self {
            is_tty,
            color,
            quiet,
            start_time: Instant::now(),
            phase_label: "collecting ...",
            collected: false,
            total: 0,
            workers: 1,
            done: 0,
            col: 0,
            row_buf: String::new(),
            last_file: String::new(),
            spinner_idx: 0,
            finished: false,
        }
    }

    fn percent(&self) -> usize {
        (self.done.min(self.total) * 100)
            .checked_div(self.total)
            .unwrap_or(100) as usize
    }

    fn mark(&self, ch: char) -> &'static str {
        const PLAIN: [&str; 4] = [".", "F", "s", "R"];
        const COLOR: [&str; 4] = [
            "\x1b[32m.\x1b[0m",
            "\x1b[1;31mF\x1b[0m",
            "\x1b[33ms\x1b[0m",
            "\x1b[36mR\x1b[0m",
        ];
        let i = ['.', 'F', 's'].iter().position(|&c| c == ch).unwrap_or(3);
        if self.color { COLOR[i] } else { PLAIN[i] }
    }

    fn short_file(&self, max_chars: usize) -> String {
        if self.last_file.is_empty() || max_chars < 4 {
            return String::new();
        }
        let norm = self.last_file.replace('\\', "/");
        let cand = if norm.chars().count() <= max_chars {
            &norm
        } else {
            norm.rsplit('/').next().unwrap_or(&norm)
        };
        if cand.chars().count() <= max_chars {
            return format!(" · {cand}");
        }
        let tail: Vec<char> = cand.chars().rev().take(max_chars - 1).collect();
        format!(" · …{}", tail.into_iter().rev().collect::<String>())
    }

    fn format_ticker(&self) -> String {
        let spin = SPINNER[self.spinner_idx % SPINNER.len()];
        let elapsed = self.start_time.elapsed().as_secs_f64();
        if !self.collected {
            return format!("\r\x1b[2K{spin} {} ({elapsed:.1}s)", self.phase_label);
        }
        let pct = self.percent();
        let (d0, d1) = if self.color {
            ("\x1b[2m", "\x1b[0m")
        } else {
            ("", "")
        };
        if self.col == 0 {
            let unit = ["workers", "worker"][usize::from(self.workers == 1)];
            let head = format!(
                "{spin} [{pct:>3}%] {}/{} · {} {unit} · {elapsed:.1}s",
                self.done, self.total, self.workers
            );
            let rem = MAX_LINE_COLS.saturating_sub(head.chars().count() + 3);
            return format!("\r\x1b[2K{d0}{head}{}{d1}", self.short_file(rem));
        }
        // Keep the live suffix on the same visual line so `\r\x1b[2K` never leaves ghost rows.
        let full = format!(
            "  {spin} [{pct:>3}%] {}/{} · {elapsed:.1}s",
            self.done, self.total
        );
        let compact = format!("  [{pct:>3}%] {spin}");
        let suffix = [full, compact]
            .into_iter()
            .find(|s| self.col + s.chars().count() <= MAX_LINE_COLS)
            .unwrap_or_default();
        if suffix.is_empty() {
            format!("\r\x1b[2K{}", self.row_buf)
        } else {
            format!("\r\x1b[2K{}{d0}{suffix}{d1}", self.row_buf)
        }
    }

    fn write_ticker(&self, out: &mut impl Write) {
        if self.is_tty
            && !self.finished
            && (self.collected || !self.quiet)
            && !(self.collected && self.total == 0)
        {
            let _ = out.write_all(self.format_ticker().as_bytes());
            let _ = out.flush();
        }
    }

    fn handle_event_to(&mut self, ev: &Value, out: &mut impl Write) {
        if self.finished {
            return;
        }
        match ev["phase"].as_str() {
            Some("collecting") if !self.collected => {
                self.phase_label = "collecting ...";
                self.write_ticker(out);
            }
            Some("collected") => {
                self.total = ev["total"].as_u64().unwrap_or(self.total);
                self.workers = ev["workers"].as_u64().unwrap_or(1).max(1);
                self.collected = true;
                let mut buf = String::from(if self.is_tty { "\r\x1b[2K" } else { "" });
                if !self.quiet {
                    let _ = writeln!(buf, "collected {} items", self.total);
                }
                let _ = out.write_all(buf.as_bytes());
                self.write_ticker(out);
            }
            Some("step") => {
                if let Some(f) = ev["file"].as_str().filter(|s| !s.is_empty()) {
                    self.last_file = f.into();
                }
                let counts = [
                    ('R', ev["reruns"].as_u64().unwrap_or(0), 0u64),
                    ('.', ev["passed"].as_u64().unwrap_or(0), 1),
                    ('F', ev["failed"].as_u64().unwrap_or(0), 1),
                    ('s', ev["skipped"].as_u64().unwrap_or(0), 1),
                ];
                if counts.iter().all(|&(_, n, _)| n == 0) {
                    return;
                }
                let mut buf = String::from(if self.is_tty { "\r\x1b[2K" } else { "" });
                for (ch, n, inc) in counts {
                    let rendered = self.mark(ch);
                    for _ in 0..n {
                        self.done += inc;
                        if self.is_tty {
                            self.row_buf.push_str(rendered);
                        } else {
                            buf.push_str(rendered);
                        }
                        self.col += 1;
                        if self.col >= ROW_WIDTH {
                            let _ = writeln!(buf, "{} [{:>3}%]", self.row_buf, self.percent());
                            self.row_buf.clear();
                            self.col = 0;
                        }
                    }
                }
                if self.is_tty && (self.col > 0 || (self.collected && self.done < self.total)) {
                    buf.push_str(&self.format_ticker());
                }
                let _ = out.write_all(buf.as_bytes());
                let _ = out.flush();
            }
            _ => {}
        }
    }

    fn finish_to(&mut self, out: &mut impl Write) {
        if self.finished {
            return;
        }
        self.finished = true;
        let mut buf = String::from(if self.is_tty { "\r\x1b[2K" } else { "" });
        if self.col > 0 {
            let pad = ROW_WIDTH.saturating_sub(self.col);
            let pct = if self.done >= self.total || self.total == 0 {
                100
            } else {
                self.percent()
            };
            let _ = writeln!(buf, "{}{:pad$} [{pct:>3}%]", self.row_buf, "");
            self.row_buf.clear();
            self.col = 0;
        }
        let _ = out.write_all(buf.as_bytes());
        let _ = out.flush();
    }
}

pub struct ProgressRenderer {
    state: Arc<Mutex<ProgressState>>,
    enabled: bool,
    stop: Arc<AtomicBool>,
    ticker: Option<JoinHandle<()>>,
}

impl ProgressRenderer {
    pub fn new(mode: ProgressMode, llm: bool, quiet: bool) -> Self {
        let is_tty = std::io::stdout().is_terminal();
        let color = is_tty
            && std::env::var_os("NO_COLOR").is_none()
            && std::env::var("TERM").ok().as_deref() != Some("dumb");
        Self {
            state: Arc::new(Mutex::new(ProgressState::new(is_tty, color, quiet))),
            enabled: mode.is_enabled(llm),
            stop: Arc::new(AtomicBool::new(false)),
            ticker: None,
        }
    }

    pub fn begin_startup(&mut self, starting_daemon: bool) {
        if !self.enabled {
            return;
        }
        let is_tty = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.quiet {
                return;
            }
            st.start_time = Instant::now();
            st.phase_label = if starting_daemon {
                "collecting ... (starting warm daemon)"
            } else {
                "collecting ..."
            };
            st.write_ticker(&mut std::io::stdout().lock());
            st.is_tty
        };
        if !is_tty || self.ticker.is_some() {
            return;
        }
        let (stop, state) = (Arc::clone(&self.stop), Arc::clone(&self.state));
        self.ticker = Some(thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                thread::park_timeout(Duration::from_millis(100));
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                if stop.load(Ordering::Relaxed) || st.finished {
                    break;
                }
                st.spinner_idx = st.spinner_idx.wrapping_add(1);
                st.write_ticker(&mut std::io::stdout().lock());
            }
        }));
    }

    pub fn handle_event(&self, ev: &Value) {
        if self.enabled {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.handle_event_to(ev, &mut std::io::stdout().lock());
        }
    }

    fn stop_ticker(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.ticker.take() {
            h.thread().unpark();
            let _ = h.join();
        }
    }

    pub fn finish(&mut self) {
        self.stop_ticker();
        if self.enabled {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.finish_to(&mut std::io::stdout().lock());
        }
    }
}

impl Drop for ProgressRenderer {
    fn drop(&mut self) {
        self.stop_ticker();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn progress_mode_wrapping_and_reruns() {
        assert!(!ProgressMode::Auto.is_enabled(true));
        assert!(!ProgressMode::Always.is_enabled(true));
        assert!(!ProgressMode::Never.is_enabled(false));
        assert!(ProgressMode::Always.is_enabled(false));
        assert_eq!(ProgressMode::parse("always").unwrap(), ProgressMode::Always);
        assert!(ProgressMode::parse("bogus").is_err());

        let mut st = ProgressState::new(false, false, false);
        let mut buf = Vec::new();
        for ev in [
            json!({"phase": "collected", "total": 68, "workers": 4}),
            json!({"phase": "step", "passed": 64}),
            json!({"phase": "step", "passed": 2, "failed": 1, "skipped": 1}),
        ] {
            st.handle_event_to(&ev, &mut buf);
        }
        st.finish_to(&mut buf);
        let text = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "collected 68 items");
        assert_eq!(lines[1], format!("{} [ 94%]", ".".repeat(64)));
        assert_eq!(lines[2], format!("..Fs{} [100%]", " ".repeat(60)));

        let mut rq = ProgressState::new(false, false, true);
        let mut rbuf = Vec::new();
        for ev in [
            json!({"phase": "collected", "total": 2, "workers": 2}),
            json!({"phase": "step", "reruns": 2, "passed": 1}),
        ] {
            rq.handle_event_to(&ev, &mut rbuf);
        }
        assert_eq!((rq.done, rq.percent()), (1, 50));
        rq.handle_event_to(&json!({"phase": "step", "passed": 1}), &mut rbuf);
        rq.finish_to(&mut rbuf);
        let out = String::from_utf8(rbuf).unwrap();
        assert_eq!(out, format!("RR..{} [100%]\n", " ".repeat(60)));
    }
}
