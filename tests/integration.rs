//! Integration tests against a live DNS server. Ignored by default; run them with
//!
//!     DNSMARK_TEST_SERVER=<ip> cargo test --test integration -- --ignored --test-threads 1
//!
//! - `DNSMARK_TEST_SERVER`: the target (default 192.168.1.10). It must answer on UDP and
//!   TCP port 53.
//! - `DNSMARK_TEST_SERVER2`: a second target reached through another NIC (multi-NIC test;
//!   skipped when unset).
//! - `DNSMARK_BIN`: binary to run instead of the one cargo built, so that the compiled test
//!   binary can be carried to the machine that reaches the target.
//!
//! Every test checks what the run measured, not only that it exited 0.

use std::process::{Command, Output};

fn server() -> String {
    std::env::var("DNSMARK_TEST_SERVER").unwrap_or_else(|_| "192.168.1.10".to_string())
}

fn dnsmark() -> Command {
    let bin = std::env::var("DNSMARK_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_dnsmark").to_string());
    Command::new(bin)
}

fn text(out: &Output) -> String {
    format!(
        "status: {}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Run dnsmark with `--json` and return its `statistics` object.
fn run_stats(args: &[&str]) -> serde_json::Value {
    let out = dnsmark().args(args).args(["-q", "--json"]).output().expect("run dnsmark");
    assert!(out.status.success(), "dnsmark {:?} failed\n{}", args, text(&out));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e})\n{}", text(&out)));
    doc["statistics"].clone()
}

fn count(stats: &serde_json::Value, key: &str) -> u64 {
    stats[key].as_u64().unwrap_or_else(|| panic!("no integer '{key}' in {stats}"))
}

/// A small query file, written where the test runs.
fn query_file() -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("dnsmark-it-{}.txt", std::process::id()));
    std::fs::write(&path, "www.google.com A\nwww.github.com A\nwww.debian.org A\nexample.org AAAA\n")
        .expect("write query file");
    path
}

#[test]
#[ignore]
fn a_udp_run_completes_its_queries() {
    let file = query_file();
    let s = run_stats(&["-s", &server(), "-d", file.to_str().unwrap(), "-c", "2", "-Q", "1000", "-l", "3"]);
    let (sent, done) = (count(&s, "queries_sent"), count(&s, "queries_completed"));
    assert!(sent >= 2_000, "about 3,000 queries were asked for, {sent} sent");
    assert!(done * 100 >= sent * 99, "{done} completed out of {sent}");
}

#[test]
#[ignore]
fn random_mode_sends_a_new_name_for_every_query() {
    let s = run_stats(&["-s", &server(), "--random", "--verify-unique", "-c", "2", "-Q", "2000", "-l", "2"]);
    let sent = count(&s, "queries_sent");
    assert!(sent > 0);
    assert_eq!(count(&s, "distinct_names"), sent, "one distinct name per query sent");
}

#[test]
#[ignore]
fn ramp_mode_reports_a_capacity() {
    let out = dnsmark()
        .args(["-s", &server(), "--ramp", "-q"])
        .env("DNSMARK_RAMP_PRIME", "1")
        .output()
        .expect("run dnsmark ramp");
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Capacity:"), "no capacity line\n{}", text(&out));
}

#[test]
#[ignore]
fn json_output_is_one_document_with_its_fields() {
    let s = run_stats(&["-s", &server(), "-c", "2", "-Q", "1000", "-l", "2"]);
    for key in ["queries_sent", "queries_completed", "queries_lost", "timeouts", "errors",
                "avg_qps", "p50_us", "p99_us", "run_time_s"] {
        assert!(s.get(key).is_some(), "statistics.{key} is missing in {s}");
    }
    assert!(count(&s, "p50_us") > 0, "a completed run has a median latency");
}

#[test]
#[ignore]
fn a_target_that_never_answers_ends_cleanly_with_no_completion() {
    // Port 9 (discard): nothing answers DNS there.
    let s = run_stats(&["-s", &server(), "-p", "9", "-c", "2", "-Q", "200", "-l", "2", "-t", "200"]);
    assert_eq!(count(&s, "queries_completed"), 0);
}

#[test]
#[ignore]
fn a_tcp_run_completes_its_queries_on_persistent_connections() {
    let s = run_stats(&["-s", &server(), "--protocol", "tcp", "-c", "2", "-Q", "1000", "-l", "3"]);
    let (sent, done) = (count(&s, "queries_sent"), count(&s, "queries_completed"));
    assert!(sent >= 2_000, "about 3,000 queries were asked for, {sent} sent");
    assert!(done * 100 >= sent * 99, "{done} completed out of {sent}");
    assert_eq!(count(&s, "errors"), 0, "no connection was lost with queries in flight");
}

#[test]
#[ignore]
fn a_signal_during_warm_up_still_reports_what_was_sent() {
    // -l 30 has a 5 s warm-up; interrupt it after 2 s.
    let child = dnsmark()
        .args(["-s", &server(), "-c", "2", "-Q", "1000", "-l", "30", "-q", "--json"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn dnsmark");
    std::thread::sleep(std::time::Duration::from_secs(2));
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT); }
    let out = child.wait_with_output().expect("wait dnsmark");
    assert!(out.status.success(), "{}", text(&out));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e})\n{}", text(&out)));
    let s = &doc["statistics"];
    assert!(count(s, "queries_sent") >= 1_000, "about 2,000 queries went out before the signal: {s}");
    assert!(s["run_time_s"].as_f64().unwrap_or(0.0) >= 1.0, "the window is the time actually run: {s}");
}

#[test]
#[ignore]
fn two_targets_on_two_nics_are_both_measured() {
    let Ok(second) = std::env::var("DNSMARK_TEST_SERVER2") else {
        eprintln!("DNSMARK_TEST_SERVER2 is not set: multi-NIC test skipped");
        return;
    };
    let s = run_stats(&["-s", &server(), "-s", &second, "-c", "2", "-Q", "2000", "-l", "3", "--nic-stats"]);
    let (sent, done) = (count(&s, "queries_sent"), count(&s, "queries_completed"));
    assert!(sent >= 4_000, "about 6,000 queries were asked for, {sent} sent");
    assert!(done * 100 >= sent * 99, "{done} completed out of {sent}");
}
