use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use crossterm::{
    cursor::Show,
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Style},
    widgets::{Block, Borders, Gauge, Paragraph, Sparkline},
    Terminal,
};

use crate::config::Config;
use crate::stats::StatsCollector;

/// How often the keyboard is polled and the screen redrawn.
const REFRESH: Duration = Duration::from_millis(100);
/// Length of one throughput sample: the figures shown are queries per second.
const SAMPLE: Duration = Duration::from_secs(1);
/// Samples kept for the sparkline.
const HISTORY: usize = 60;

/// Puts the terminal back as it was, on every way out of the dashboard (return, error, panic
/// unwinding): a terminal left in raw mode on the alternate screen is unusable.
struct TerminalGuard;

/// Set while the dashboard owns the terminal.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Give the terminal back if the dashboard has it. Called on drop and by the panic hook (the
/// release profile aborts on panic: no destructor runs there).
pub fn restore_terminal() {
    if ACTIVE.swap(false, std::sync::atomic::Ordering::SeqCst) {
        let _ = disable_raw_mode();
        let _ = execute!(std::io::stdout(), LeaveAlternateScreen, Show);
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) { restore_terminal(); }
}

/// Completions per second over `dt`, from two readings of the completed counter. The counter
/// restarts from zero when the measurement window opens: that sample reads 0, not a wrap.
fn rate_per_second(before: u64, after: u64, dt: Duration) -> u64 {
    let secs = dt.as_secs_f64();
    if secs <= 0.0 { return 0; }
    (after.saturating_sub(before) as f64 / secs).round() as u64
}

/// Live dashboard. Blocking: run it on its own thread (`spawn_blocking`), not on a runtime
/// worker. A display failure ends the dashboard, not the measurement.
pub fn run_tui(stats: Arc<StatsCollector>, shutdown: Arc<AtomicBool>, config: Arc<Config>) {
    if let Err(e) = tui_loop(stats, shutdown, config) {
        eprintln!("[dnsmark] live display stopped ({e}); the run continues.");
    }
}

fn tui_loop(
    stats: Arc<StatsCollector>,
    shutdown: Arc<AtomicBool>,
    config: Arc<Config>,
) -> anyhow::Result<()> {
    enable_raw_mode()?;
    ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
    let _restore = TerminalGuard;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;

    let start = Instant::now();
    let mut qps_history: Vec<u64> = Vec::with_capacity(HISTORY);
    let mut sample_at = start;
    let mut sample_completed = stats.completed.load(Ordering::Relaxed);
    let mut current_qps = 0u64;
    let mut snap = stats.snapshot(0.0);

    while !shutdown.load(Ordering::Relaxed) {
        let now = Instant::now();
        let elapsed = now.duration_since(start).as_secs_f64();

        // Progress is that of the measurement window, not of the dashboard: the warm-up (5 s
        // on runs longer than that) is not part of -l, and counting it filled the bar early.
        let window = stats.window_open_secs();
        // One throughput sample (and one latency read) per second, not per redraw.
        let since = now.duration_since(sample_at);
        if since >= SAMPLE {
            let completed = stats.completed.load(Ordering::Relaxed);
            current_qps = rate_per_second(sample_completed, completed, since);
            sample_completed = completed;
            sample_at = now;
            if qps_history.len() >= HISTORY { qps_history.remove(0); }
            qps_history.push(current_qps);
            snap = stats.snapshot(window.unwrap_or(elapsed));
        }
        let peak_qps = qps_history.iter().copied().max().unwrap_or(0);

        let sent = stats.sent.load(Ordering::Relaxed);
        let completed = stats.completed.load(Ordering::Relaxed);
        let timeouts = stats.timeouts.load(Ordering::Relaxed);
        let errors = stats.errors.load(Ordering::Relaxed);
        let noerror = stats.rcode_noerror.load(Ordering::Relaxed);
        let nxdomain = stats.rcode_nxdomain.load(Ordering::Relaxed);
        let servfail = stats.rcode_servfail.load(Ordering::Relaxed);
        let refused = stats.rcode_refused.load(Ordering::Relaxed);

        let progress = match window {
            Some(w) if config.duration_secs > 0 && !config.ramp =>
                ((w / config.duration_secs as f64) * 100.0).min(100.0) as u16,
            _ => 0,
        };
        let server_str = format!("{}:{}  {}", config.server, config.port, config.protocol.as_str());
        let time_str = match window {
            _ if config.ramp => format!("{:.1}s", elapsed),
            Some(w) => format!("{:.1}s / {}s", w.min(config.duration_secs as f64), config.duration_secs),
            None => format!("warm-up {:.1}s", elapsed),
        };
        let title = format!(" dnsmark {}  {}  {} ", env!("CARGO_PKG_VERSION"), server_str, time_str);

        terminal.draw(|f| {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3), // title + progress
                    Constraint::Length(3), // QPS sparkline
                    Constraint::Length(3), // latency
                    Constraint::Length(4), // counters
                    Constraint::Length(1), // footer
                ])
                .split(f.area());

            let gauge = Gauge::default()
                .block(Block::default().title(title.as_str()).borders(Borders::ALL))
                .gauge_style(Style::default().fg(Color::Green))
                .percent(progress);
            f.render_widget(gauge, chunks[0]);

            let qps_title = format!(
                " Completed q/s (1 s samples)  current: {}  target: {}  peak: {} ",
                current_qps,
                if config.qps > 0 { config.qps.to_string() } else { "-".to_string() },
                peak_qps
            );
            let sparkline = Sparkline::default()
                .block(Block::default().title(qps_title.as_str()).borders(Borders::ALL))
                .data(&qps_history)
                .style(Style::default().fg(Color::Yellow));
            f.render_widget(sparkline, chunks[1]);

            let lat_text = format!(
                "  p50: {:.3}ms    p95: {:.3}ms    p99: {:.3}ms    p999: {:.3}ms",
                snap.p50_us as f64 / 1000.0,
                snap.p95_us as f64 / 1000.0,
                snap.p99_us as f64 / 1000.0,
                snap.p999_us as f64 / 1000.0,
            );
            let lat = Paragraph::new(lat_text)
                .block(Block::default().title(" Latency ").borders(Borders::ALL));
            f.render_widget(lat, chunks[2]);

            let cnt_text = format!(
                "  Sent: {:>10}   Recv: {:>10}   Timeout: {:>8}   Error: {:>8}\n  NOERROR: {:>8}   NXDOMAIN: {:>8}   SERVFAIL: {:>4}   REFUSED: {:>4}",
                sent, completed, timeouts, errors, noerror, nxdomain, servfail, refused
            );
            let cnt = Paragraph::new(cnt_text)
                .block(Block::default().title(" Counters ").borders(Borders::ALL));
            f.render_widget(cnt, chunks[3]);

            let footer = Paragraph::new("  [q] or Ctrl-C: stop and print the result   [r] clear the graph")
                .style(Style::default().fg(Color::DarkGray));
            f.render_widget(footer, chunks[4]);
        })?;

        // The keyboard poll is the refresh tick.
        if event::poll(REFRESH)? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Release { continue; }
                match key.code {
                    // Raw mode turns Ctrl-C into a key: without this it did nothing at all.
                    KeyCode::Char('c') | KeyCode::Char('C')
                        if key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        shutdown.store(true, Ordering::Relaxed);
                    }
                    KeyCode::Char('q') | KeyCode::Char('Q') => {
                        shutdown.store(true, Ordering::Relaxed);
                    }
                    KeyCode::Char('r') | KeyCode::Char('R') => qps_history.clear(),
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_displayed_rate_is_per_second_whatever_the_sampling_period() {
        assert_eq!(rate_per_second(0, 50_000, Duration::from_millis(100)), 500_000);
        assert_eq!(rate_per_second(1_000, 501_000, Duration::from_secs(1)), 500_000);
        assert_eq!(rate_per_second(0, 1_000_000, Duration::from_secs(2)), 500_000);
    }

    #[test]
    fn a_counter_reset_reads_as_zero_not_as_a_wrap() {
        assert_eq!(rate_per_second(900_000, 10, Duration::from_secs(1)), 0);
        assert_eq!(rate_per_second(5, 5, Duration::ZERO), 0);
    }
}
