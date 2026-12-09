The shared-session tests in `filter_ports.rs` each run their app on a separate local port, so they no longer fail intermittently when they run in parallel.
