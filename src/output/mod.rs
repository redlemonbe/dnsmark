pub mod csv;
pub mod json;
pub mod text;
pub mod tui;

use crate::config::Config;
use crate::stats::StatsSnapshot;

/// Line-rate context — answers "is this throughput limited by the server, or by the
/// Ethernet link?" from dnsmark's OWN hardware observations: the authoritative reply
/// rate (`server_rx_qps`, NIC rx counter), the average on-wire reply size
/// (`server_rx_avg_bytes`, NIC rx_bytes/rx_packets), and the egress-NIC link speed
/// (`link_mbps`). No receiver-side reading. `None` when the ingredients are absent
/// (e.g. non-XDP build, or NIC counters unavailable).
pub struct LineRate {
    pub rate_qps: f64,
    pub avg_reply_bytes: f64,
    pub link_mbps: u64,
    pub line_rate_pps: f64,
    pub pct: f64,
    /// True once the link is effectively saturated (≥ 90 % of line rate).
    pub wire_bound: bool,
}

/// Compute the line-rate context for a completed run. See [`LineRate`].
pub fn line_rate(snap: &StatsSnapshot) -> Option<LineRate> {
    // Prefer the authoritative NIC-measured reply rate; fall back to the userspace
    // round-trip if the hardware counter was unavailable.
    let rate_qps = snap.server_rx_qps.filter(|&r| r > 0.0).unwrap_or(snap.avg_qps);
    let avg_reply_bytes = snap.server_rx_avg_bytes?;
    let link_mbps = snap.link_mbps?;
    if rate_qps <= 0.0 || avg_reply_bytes <= 0.0 || link_mbps == 0 {
        return None;
    }
    // On-wire footprint per frame = L2 frame + 4 B FCS + 8 B preamble/SFD + 12 B IFG.
    let on_wire = avg_reply_bytes + 24.0;
    let line_rate_pps = (link_mbps as f64 * 1_000_000.0) / (on_wire * 8.0);
    let pct = if line_rate_pps > 0.0 { rate_qps / line_rate_pps * 100.0 } else { 0.0 };
    Some(LineRate {
        rate_qps,
        avg_reply_bytes,
        link_mbps,
        line_rate_pps,
        pct,
        wire_bound: pct >= 90.0,
    })
}

/// A fixed-rate run (`-Q`) that sent less than it was asked to: (rate sent, rate asked).
///
/// A closed loop cannot send faster than its window turns over (in flight <= clients x
/// max-outstanding, each slot busy for one round trip), and a generator can simply be too
/// slow. Either way the run did not offer `-Q`, and a result read as "at -Q" would be wrong:
/// an AF_XDP closed loop asked for 1,000,000 q/s with a window of 100 sent 534,000 and said
/// nothing. The tolerance is 3 %.
pub fn rate_shortfall(snap: &StatsSnapshot, config: &Config) -> Option<(f64, u64)> {
    if config.qps == 0 || config.ramp || snap.run_time_s <= 0.0 { return None; }
    let sent = snap.queries_sent as f64 / snap.run_time_s;
    (sent < config.qps as f64 * 0.97).then_some((sent, config.qps))
}

/// The sentence that goes with [`rate_shortfall`].
pub fn rate_shortfall_note(sent: f64, asked: u64, config: &Config) -> String {
    let window = if config.max_outstanding > 0 {
        format!(" The in-flight window ({} per client) bounds a closed loop: raise \
                 --max-outstanding or -c, or check that the target answers fast enough.",
                config.max_outstanding)
    } else {
        String::new()
    };
    format!("REQUESTED RATE NOT REACHED: {:.0} q/s sent for the {} q/s asked with -Q ({:.0} %). \
             This run did not offer -Q.{}", sent, asked, sent / asked as f64 * 100.0, window)
}

pub fn print_output(snap: &StatsSnapshot, config: &Config) -> anyhow::Result<()> {
    if config.json_output {
        json::print_json(snap, config)?;
    } else {
        text::print_result(snap, config);
    }

    if let Some(ref csv_path) = config.csv_file {
        csv::write_csv(snap, csv_path)?;
    }

    Ok(())
}

#[cfg(test)]
mod rate_tests {
    use super::rate_shortfall;

    fn snap(sent: u64, secs: f64) -> crate::stats::StatsSnapshot {
        let mut s = crate::stats::StatsCollector::new().snapshot(secs);
        s.queries_sent = sent;
        s.run_time_s = secs;
        s
    }

    fn config(qps: u64, ramp: bool) -> crate::config::Config {
        crate::config::Config::for_tests(qps, ramp)
    }

    #[test]
    fn a_run_that_sent_half_of_q_says_so() {
        let got = rate_shortfall(&snap(2_670_000, 5.0), &config(1_000_000, false));
        assert_eq!(got.map(|(sent, asked)| (sent.round() as u64, asked)), Some((534_000, 1_000_000)));
    }

    #[test]
    fn a_run_at_its_rate_an_unlimited_run_and_a_ramp_say_nothing() {
        assert!(rate_shortfall(&snap(4_990_000, 5.0), &config(1_000_000, false)).is_none());
        assert!(rate_shortfall(&snap(10, 5.0), &config(0, false)).is_none());
        assert!(rate_shortfall(&snap(10, 5.0), &config(1_000_000, true)).is_none());
    }
}
