# Profiling mode

Profiling mode lets the person who hosts Marquee Self-Hosted measure what the server costs under real use: request latency, extension runs, the extension stream proxy, TMDB, AniList and Stremio calls, cache hit rates, SQLite time and process resources. It is off by default. When it is off, the request path is the same as a build without it: no extra router layer, no clock reads at the instrumented call sites and no stored samples. Each call site does one atomic load to see that profiling is off.

Sources: `src-tauri/src/profiling/` (configuration, registry, middleware, process sampling), `src-tauri/src/server/mod.rs` (the `/api/metrics` route and per-command timing), `src-tauri/src/db/mod.rs` (database timing), `src-tauri/src/ext/host.rs` and `src-tauri/src/ext/service.rs` (extension runs), `src-tauri/src/tmdb/`, `src-tauri/src/anilist/client.rs`, `src-tauri/src/stremio/service.rs` and `src-tauri/src/ext/pstream_proxy.rs` (upstream calls), `src-tauri/src/security/keyring.rs` (secret store reads).

## Turning it on

| Name                              | What it does                                                                                | Default    |
| --------------------------------- | ------------------------------------------------------------------------------------------- | ---------- |
| `MARQUEE_PROFILING`               | Truthy values `1`, `true`, `on`, `yes` turn profiling on. Falsy values `0`, `false`, `off`, `no` or unset keep it off. Any other value fails startup. | Off.       |
| `MARQUEE_PROFILING_SERVER_TIMING` | Truthy values `1`, `true`, `on`, `yes` add a `Server-Timing` header to every authenticated response. Falsy values `0`, `false`, `off`, `no` or unset keep it off. Any other value fails startup. | Off.       |
| `MARQUEE_PROFILING_LOG_SECS`      | Seconds between resource log lines. `0` turns the line off. Values from 1 to 4 are raised to 5. | `60`.      |
| `MARQUEE_METRICS_BIND_ADDR`       | Address for a separate metrics-only listener.                                               | Not bound. |

The three options need `MARQUEE_PROFILING=1`. Setting one without it, or giving a value that does not parse, stops the server at startup with a configuration error. A host is never left thinking it is measuring when it is not.

Restart the server after changing any of them. Turn profiling off again when you have the numbers you need. The registry is small, but it is not free.

## What it records

All metrics are kept in memory and reset when the server restarts.

| Metric                                     | Labels                       | Meaning                                                                                                                                                      |
| ------------------------------------------ | ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `marquee_http_request_duration_seconds`    | `route`, `method`, `status`  | Request arrival to response headers.                                                                                                                         |
| `marquee_http_response_body_seconds`       | `route`                      | Response headers until the body finished or the client left. Long values on `/extension-stream/{entry_id}`, `/media/...` and `/native/...` are open streams. |
| `marquee_http_response_bytes_total`        | `route`                      | Body bytes sent. Divide by time for stream throughput.                                                                                                       |
| `marquee_invoke_duration_seconds`          | `command`, `outcome`         | One `/api/invoke` command. `outcome` is `ok` or the error code.                                                                                              |
| `marquee_db_wait_seconds`                  | none                         | Time a database call waited for a blocking thread and the single connection lock.                                                                            |
| `marquee_db_exec_seconds`                  | none                         | Time a database call held the connection.                                                                                                                    |
| `marquee_extension_queue_seconds`          | `extension`, `op`            | Time an extension call waited for a host slot and its per-extension lock.                                                                                    |
| `marquee_extension_run_duration_seconds`   | `extension`, `op`, `outcome` | One QuickJS run, from runtime start to result.                                                                                                               |
| `marquee_extension_heap_bytes`             | `extension`, `op`            | QuickJS heap still allocated when the op returned. It is not a peak.                                                                                         |
| `marquee_extension_fetch_duration_seconds` | `extension`, `outcome`       | One fetch an extension made through the host bridge.                                                                                                         |
| `marquee_extension_fetch_bytes_total`      | `extension`                  | Bytes those fetches returned.                                                                                                                                |
| `marquee_upstream_duration_seconds`        | `service`, `outcome`         | Upstream call time. `service` is `tmdb`, `anilist`, `stremio_manifest`, `stremio_streams`, `stremio_meta` or `extension_stream`.                             |
| `marquee_upstream_rate_limit_wait_seconds` | `service`                    | Time spent in the local TMDB or AniList rate limiter.                                                                                                        |
| `marquee_cache_lookups_total`              | `cache`, `kind`, `result`    | TMDB metadata cache lookups. `result` is `fresh`, `revalidated`, `stale` or `miss`.                                                                          |
| `marquee_secret_store_read_seconds`        | none                         | One read and decrypt of the secret store file.                                                                                                               |

These are sampled when the page is read:

| Metric                                       | Meaning                                                    |
| -------------------------------------------- | ---------------------------------------------------------- |
| `marquee_process_uptime_seconds`             | Seconds since profiling started.                           |
| `marquee_process_resident_memory_bytes`      | Resident set size.                                         |
| `marquee_process_resident_memory_peak_bytes` | Peak resident set size.                                    |
| `marquee_process_cpu_seconds_total`          | User and system CPU time.                                  |
| `marquee_process_threads`                    | Operating system threads, Tokio blocking threads included. |
| `marquee_process_open_fds`                   | Open file descriptors.                                     |
| `marquee_tokio_workers`                      | Tokio worker threads.                                      |
| `marquee_tokio_alive_tasks`                  | Spawned Tokio tasks not yet finished.                      |
| `marquee_tokio_global_queue_depth`           | Tasks waiting in the Tokio global queue.                   |

The process figures read `/proc/self`, so they appear on Linux only. CPU time assumes the kernel's fixed user tick rate of 100 per second.

### What labels can contain

Labels are route templates such as `/extension-stream/{entry_id}`, never the filled-in path. They are command names, extension manifest ids, op names, service names, status classes and error codes. They never contain a subject, a tenant id, a URL, a host, a header or a token. Extension stream upstream hosts stay hidden, as they are from the browser.

An extension id is the manifest id, so two tenants that install the same pack share one series. A command name that the server does not know is recorded as `unknown`. Each metric keeps up to 256 distinct label sets, plus one overflow series whose labels read `other`; later new label sets fold into that overflow series. A caller cannot grow memory by inventing names.

## Reading the metrics

### Through the front proxy

`GET /api/metrics` returns Prometheus text. It sits behind the front proxy proof and the `Remote-User` check like every other route, and it answers only the install owner. The owner comes from `users.role`, never from a header. It answers not found when profiling is off, for a subject the server has never seen and for a member. Reading it never claims a user row.

```bash
# Run from a shell that the front proxy already signs in as the owner.
curl -s https://marquee.example/api/metrics
```

A scraper that cannot pass the front proxy sign-in cannot use this route. Use the listener below instead.

### The metrics-only listener

`MARQUEE_METRICS_BIND_ADDR` binds a second listener that serves `GET /metrics` and nothing else. It has no front proxy check, because a scraper has no Remote-User. It serves the same aggregate text as `/api/metrics` and no user data, no command and no static file. Every other path answers not found.

This is a deliberate opening, so treat it as one:

- Prefer a loopback address such as `127.0.0.1:9787` when the scraper runs on the same host or in the same network namespace.
- In a container, bind it only on a private network that holds the scraper, for example a separate internal compose network. The server logs a warning when the address is not loopback.
- Never publish it. It is not the app port, and the rule that the app port stays unpublished applies to it too.

### Server-Timing

With `MARQUEE_PROFILING_SERVER_TIMING=1`, every authenticated response carries a header like this:

```text
Server-Timing: db;dur=1.8;desc="3", upstream;dur=212.4;desc="1", total;dur=216.0
```

Only phases that ran appear. `dur` is milliseconds and `desc` is the number of calls. `db`, `upstream` and `ext` add up the awaited time of each call, so calls that overlap can add up to more than `total`. The browser developer tools show the header in the network timing panel.

The header goes to every signed-in user, not only the owner. Upstream and cache timings can hint whether shared metadata was already cached, which says a little about what other users have opened. Turn this on for a measuring session on a trusted install, then turn it off.

### The resource log

With profiling on, the server logs one line every `MARQUEE_PROFILING_LOG_SECS` seconds:

```text
INFO profiling resource sample rss_bytes=23519232 peak_rss_bytes=25165824 cpu_seconds=1.42 cpu_percent=0.3 threads=9 open_fds=14 tokio_alive_tasks=4 tokio_global_queue=0
```

`cpu_percent` is CPU use over the last interval, where 100 means one core. The first line has no `cpu_percent`, and a field the platform cannot read is left out.

### Span timings

With profiling on, closed tracing spans log their busy and idle time. Each `/api/invoke` command runs in a debug-level `invoke` span, so set `RUST_LOG=marquee_self_hosted_lib=debug` to see a line per command:

```text
DEBUG invoke{command=catalog_home}: close time.busy=1.20ms time.idle=310ms
```

`time.idle` is time spent waiting on the database thread, an extension or an upstream. Debug logging is noisy, so use it for short sessions.

## Useful queries

```text
# p95 latency per command over 5 minutes
histogram_quantile(0.95, sum by (le, command) (rate(marquee_invoke_duration_seconds_bucket[5m])))

# Extension stream proxy throughput in bytes per second
rate(marquee_http_response_bytes_total{route="/extension-stream/{entry_id}"}[1m])

# TMDB cache hit ratio
sum(rate(marquee_cache_lookups_total{result=~"fresh|revalidated"}[15m]))
  / sum(rate(marquee_cache_lookups_total[15m]))

# Share of database time spent waiting for the connection
rate(marquee_db_wait_seconds_sum[5m])
  / (rate(marquee_db_wait_seconds_sum[5m]) + rate(marquee_db_exec_seconds_sum[5m]))

# Slowest extensions by mean run time
sum by (extension, op) (rate(marquee_extension_run_duration_seconds_sum[15m]))
  / sum by (extension, op) (rate(marquee_extension_run_duration_seconds_count[15m]))
```

Without Prometheus, read the page twice a few minutes apart and compare the `_sum` and `_count` lines by hand.

## What it does not do

- No tokio-console. It needs a `tokio_unstable` build, which this repository does not use.
- No per-query SQLite labels. Database time is one series for the whole connection. Wait time against exec time is enough to tell lock contention from slow queries.
- No heap profiler and no flame graphs. Use `perf` or `heaptrack` against the binary for that. The metrics show where to point them.
- No data leaves the server. Nothing is pushed anywhere.
