# [S] Decide header read timeout strategy for `HttpServer`

Next: decide whether `http1::Builder::new()` (`crates/http-server/src/lib.rs:63-65`) should install a hyper timer and what `header_read_timeout` to configure.

## Goal

HTTP/1 servers built on `http-server` bound stalled request headers without closing idle keep-alive connections before a load balancer does.
Today `http1::Builder` has no `.timer(...)` (`lib.rs:63-65`), disabling hyper 1.12's default 30 s `header_read_timeout` and letting direct callers hold connection tasks open indefinitely.
In hyper 1.12 (`hyper-1.12.0/src/proto/h1/conn.rs:224`), that timer starts when waiting for a head rather than on the first byte, so a 30 s timeout closes idle keep-alive connections and causes 502s behind GCP load balancers that assume ~600 s backend keep-alive.

## Plan

Open decision: protect against slowloris without breaking GCP load balancer connection reuse.
Options: (1) install a timer with `header_read_timeout` above the load balancer keep-alive (e.g. >600 s), (2) make the timer and timeout opt-in for services not behind a load balancer, or (3) leave it disabled and rely on the load balancer.
