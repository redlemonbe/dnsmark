use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::net::TcpStream;

use super::stream::{drive, StreamClient, StreamEnd, StreamRun};

/// One TCP client: a persistent connection, reopened when the target closes it.
pub async fn run_tcp_worker(server_addr: SocketAddr, run: StreamRun) {
    // No CPU pinning here: this is an async task, and pinning from it pins whichever runtime
    // thread happens to poll it.
    let mut client = StreamClient::new();
    while !run.shutdown.load(Ordering::Relaxed) {
        let stream = match tokio::time::timeout(run.timeout, TcpStream::connect(server_addr)).await {
            Ok(Ok(s)) => s,
            failed => {
                if let Ok(Err(e)) = failed { tracing::debug!("TCP connect {}: {}", server_addr, e); }
                // No query was sent: a connection that cannot be opened is an error, not a
                // query timeout.
                run.stats.inc_error();
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        // Queries are batched into one write here; Nagle would only delay the last one.
        let _ = stream.set_nodelay(true);
        match drive(stream, &mut client, &run).await {
            StreamEnd::Shutdown => break,
            StreamEnd::Lost => {}
            // Do not hammer a target that turns the connection away.
            StreamEnd::Refused => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}
