use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::Mutex;

/// Distinct label sets kept per family. Later new label sets fold into one
/// series whose label values read `other`, so a stream of unexpected names
/// cannot grow memory without bound.
pub const MAX_SERIES_PER_FAMILY: usize = 256;
const MAX_LABEL_VALUE_BYTES: usize = 128;
pub const OVERFLOW_LABEL: &str = "other";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Counter,
    Histogram,
}

#[derive(Debug)]
pub struct Family {
    pub name: &'static str,
    pub help: &'static str,
    pub kind: Kind,
    pub buckets: &'static [f64],
}

const SECONDS: &[f64] = &[
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];
const LONG_SECONDS: &[f64] = &[0.1, 1.0, 5.0, 15.0, 60.0, 300.0, 900.0, 3600.0];
const BYTES: &[f64] = &[
    262_144.0,
    524_288.0,
    1_048_576.0,
    2_097_152.0,
    4_194_304.0,
    8_388_608.0,
    16_777_216.0,
    33_554_432.0,
    67_108_864.0,
];

pub static HTTP_DURATION: Family = Family {
    name: "marquee_http_request_duration_seconds",
    help:
        "Time from request arrival to response headers, by route template, method and status class.",
    kind: Kind::Histogram,
    buckets: SECONDS,
};
pub static HTTP_BODY_DURATION: Family = Family {
    name: "marquee_http_response_body_seconds",
    help: "Time from response headers until the body finished or the client went away.",
    kind: Kind::Histogram,
    buckets: LONG_SECONDS,
};
pub static HTTP_BYTES: Family = Family {
    name: "marquee_http_response_bytes_total",
    help: "Response body bytes sent, by route template.",
    kind: Kind::Counter,
    buckets: &[],
};
pub static INVOKE_DURATION: Family = Family {
    name: "marquee_invoke_duration_seconds",
    help: "Time spent in one /api/invoke command, by command and outcome code.",
    kind: Kind::Histogram,
    buckets: SECONDS,
};
pub static DB_WAIT: Family = Family {
    name: "marquee_db_wait_seconds",
    help: "Time a database call waited for a blocking thread and the connection lock.",
    kind: Kind::Histogram,
    buckets: SECONDS,
};
pub static DB_EXEC: Family = Family {
    name: "marquee_db_exec_seconds",
    help: "Time a database call held the connection.",
    kind: Kind::Histogram,
    buckets: SECONDS,
};
pub static EXTENSION_RUN: Family = Family {
    name: "marquee_extension_run_duration_seconds",
    help: "Wall time of one QuickJS extension run, by extension id, op and outcome code.",
    kind: Kind::Histogram,
    buckets: SECONDS,
};
pub static EXTENSION_WAIT: Family = Family {
    name: "marquee_extension_queue_seconds",
    help: "Time an extension call waited for a host slot and its per-extension lock.",
    kind: Kind::Histogram,
    buckets: SECONDS,
};
pub static EXTENSION_HEAP: Family = Family {
    name: "marquee_extension_heap_bytes",
    help: "QuickJS heap allocated when an extension run finished, by extension id and op.",
    kind: Kind::Histogram,
    buckets: BYTES,
};
pub static EXTENSION_FETCH: Family = Family {
    name: "marquee_extension_fetch_duration_seconds",
    help:
        "Time of one fetch an extension made through the host bridge, by extension id and outcome.",
    kind: Kind::Histogram,
    buckets: SECONDS,
};
pub static EXTENSION_FETCH_BYTES: Family = Family {
    name: "marquee_extension_fetch_bytes_total",
    help: "Response bytes extensions read through the host fetch bridge.",
    kind: Kind::Counter,
    buckets: &[],
};
pub static UPSTREAM_DURATION: Family = Family {
    name: "marquee_upstream_duration_seconds",
    help: "Time to response headers for an upstream call, by service and outcome.",
    kind: Kind::Histogram,
    buckets: SECONDS,
};
pub static UPSTREAM_RATE_WAIT: Family = Family {
    name: "marquee_upstream_rate_limit_wait_seconds",
    help: "Time spent waiting on the local rate limiter before an upstream call.",
    kind: Kind::Histogram,
    buckets: SECONDS,
};
pub static CACHE_LOOKUPS: Family = Family {
    name: "marquee_cache_lookups_total",
    help: "Metadata cache lookups, by cache, kind and result (fresh, revalidated, stale, miss).",
    kind: Kind::Counter,
    buckets: &[],
};
pub static SECRET_READ: Family = Family {
    name: "marquee_secret_store_read_seconds",
    help: "Time to read and decrypt one entry from the secret store file.",
    kind: Kind::Histogram,
    buckets: SECONDS,
};

/// Render order. A family appears once it has at least one series.
pub static FAMILIES: &[&Family] = &[
    &HTTP_DURATION,
    &HTTP_BODY_DURATION,
    &HTTP_BYTES,
    &INVOKE_DURATION,
    &DB_WAIT,
    &DB_EXEC,
    &EXTENSION_RUN,
    &EXTENSION_WAIT,
    &EXTENSION_HEAP,
    &EXTENSION_FETCH,
    &EXTENSION_FETCH_BYTES,
    &UPSTREAM_DURATION,
    &UPSTREAM_RATE_WAIT,
    &CACHE_LOOKUPS,
    &SECRET_READ,
];

type Labels = Vec<(&'static str, String)>;

#[derive(Debug, Clone)]
enum Series {
    Counter(u64),
    Histogram {
        counts: Vec<u64>,
        sum: f64,
        count: u64,
    },
}

#[derive(Default)]
struct Inner {
    series: BTreeMap<(&'static str, Labels), Series>,
    per_family: HashMap<&'static str, usize>,
}

#[derive(Default)]
pub struct Registry {
    inner: Mutex<Inner>,
}

impl Registry {
    pub fn observe(&self, family: &'static Family, labels: &[(&'static str, &str)], value: f64) {
        debug_assert_eq!(family.kind, Kind::Histogram);
        self.update(family, labels, |series| {
            if let Series::Histogram { counts, sum, count } = series {
                if let Some(index) = family.buckets.iter().position(|bound| value <= *bound) {
                    counts[index] += 1;
                }
                *sum += value;
                *count += 1;
            }
        });
    }

    pub fn add(&self, family: &'static Family, labels: &[(&'static str, &str)], amount: u64) {
        debug_assert_eq!(family.kind, Kind::Counter);
        self.update(family, labels, |series| {
            if let Series::Counter(total) = series {
                *total = total.saturating_add(amount);
            }
        });
    }

    fn update(
        &self,
        family: &'static Family,
        labels: &[(&'static str, &str)],
        apply: impl FnOnce(&mut Series),
    ) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let mut key = (
            family.name,
            labels
                .iter()
                .map(|(name, value)| (*name, sanitize_label(value)))
                .collect::<Labels>(),
        );
        if !inner.series.contains_key(&key) {
            let used = inner.per_family.get(family.name).copied().unwrap_or(0);
            if used >= MAX_SERIES_PER_FAMILY {
                for (_, value) in key.1.iter_mut() {
                    *value = OVERFLOW_LABEL.to_string();
                }
            }
            if !inner.series.contains_key(&key) {
                *inner.per_family.entry(family.name).or_insert(0) += 1;
                let fresh = match family.kind {
                    Kind::Counter => Series::Counter(0),
                    Kind::Histogram => Series::Histogram {
                        counts: vec![0; family.buckets.len()],
                        sum: 0.0,
                        count: 0,
                    },
                };
                inner.series.insert(key.clone(), fresh);
            }
        }
        if let Some(series) = inner.series.get_mut(&key) {
            apply(series);
        }
    }

    /// Prometheus text exposition of every recorded series.
    pub fn render(&self) -> String {
        let snapshot = match self.inner.lock() {
            Ok(inner) => inner.series.clone(),
            Err(_) => return String::new(),
        };
        let mut out = String::new();
        for family in FAMILIES {
            let mut rows = snapshot
                .iter()
                .filter(|((name, _), _)| *name == family.name)
                .peekable();
            if rows.peek().is_none() {
                continue;
            }
            let kind = match family.kind {
                Kind::Counter => "counter",
                Kind::Histogram => "histogram",
            };
            let _ = writeln!(out, "# HELP {} {}", family.name, family.help);
            let _ = writeln!(out, "# TYPE {} {kind}", family.name);
            for ((_, labels), series) in rows {
                match series {
                    Series::Counter(total) => {
                        let _ =
                            writeln!(out, "{}{} {total}", family.name, label_text(labels, None));
                    }
                    Series::Histogram { counts, sum, count } => {
                        let mut cumulative = 0;
                        for (bound, bucket) in family.buckets.iter().zip(counts) {
                            cumulative += bucket;
                            let _ = writeln!(
                                out,
                                "{}_bucket{} {cumulative}",
                                family.name,
                                label_text(labels, Some(&bound.to_string()))
                            );
                        }
                        let _ = writeln!(
                            out,
                            "{}_bucket{} {count}",
                            family.name,
                            label_text(labels, Some("+Inf"))
                        );
                        let _ =
                            writeln!(out, "{}_sum{} {sum}", family.name, label_text(labels, None));
                        let _ = writeln!(
                            out,
                            "{}_count{} {count}",
                            family.name,
                            label_text(labels, None)
                        );
                    }
                }
            }
        }
        out
    }
}

fn label_text(labels: &[(&'static str, String)], le: Option<&str>) -> String {
    if labels.is_empty() && le.is_none() {
        return String::new();
    }
    let mut parts: Vec<String> = labels
        .iter()
        .map(|(name, value)| format!("{name}=\"{value}\""))
        .collect();
    if let Some(le) = le {
        parts.push(format!("le=\"{le}\""));
    }
    format!("{{{}}}", parts.join(","))
}

/// Keep label values short and in a plain character set. Anything else
/// becomes `_`, which also removes every character Prometheus would need to
/// escape.
pub fn sanitize_label(value: &str) -> String {
    let mut out = String::with_capacity(value.len().min(MAX_LABEL_VALUE_BYTES));
    for character in value.chars() {
        if out.len() >= MAX_LABEL_VALUE_BYTES {
            break;
        }
        if character.is_ascii_alphanumeric() || "_-.:/{}*".contains(character) {
            out.push(character);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("none");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histograms_render_cumulative_buckets_sum_and_count() {
        let registry = Registry::default();
        registry.observe(&DB_EXEC, &[], 0.0005);
        registry.observe(&DB_EXEC, &[], 0.02);
        registry.observe(&DB_EXEC, &[], 99.0);
        let text = registry.render();
        assert!(text.contains("# TYPE marquee_db_exec_seconds histogram"));
        assert!(text.contains("marquee_db_exec_seconds_bucket{le=\"0.001\"} 1\n"));
        assert!(text.contains("marquee_db_exec_seconds_bucket{le=\"0.025\"} 2\n"));
        assert!(text.contains("marquee_db_exec_seconds_bucket{le=\"30\"} 2\n"));
        assert!(text.contains("marquee_db_exec_seconds_bucket{le=\"+Inf\"} 3\n"));
        assert!(text.contains("marquee_db_exec_seconds_count 3\n"));
        assert!(!text.contains("marquee_db_wait_seconds"));
    }

    #[test]
    fn counters_add_per_label_set() {
        let registry = Registry::default();
        let labels = [("cache", "tmdb"), ("kind", "detail"), ("result", "fresh")];
        registry.add(&CACHE_LOOKUPS, &labels, 1);
        registry.add(&CACHE_LOOKUPS, &labels, 2);
        registry.add(
            &CACHE_LOOKUPS,
            &[("cache", "tmdb"), ("kind", "detail"), ("result", "miss")],
            1,
        );
        let text = registry.render();
        assert!(text.contains(
            "marquee_cache_lookups_total{cache=\"tmdb\",kind=\"detail\",result=\"fresh\"} 3\n"
        ));
        assert!(text.contains(
            "marquee_cache_lookups_total{cache=\"tmdb\",kind=\"detail\",result=\"miss\"} 1\n"
        ));
    }

    #[test]
    fn label_values_are_sanitized() {
        assert_eq!(sanitize_label("/media/{server_id}"), "/media/{server_id}");
        assert_eq!(sanitize_label("a\"b\\c\nd e"), "a_b_c_d_e");
        assert_eq!(sanitize_label(""), "none");
        assert_eq!(
            sanitize_label(&"x".repeat(500)).len(),
            MAX_LABEL_VALUE_BYTES
        );
    }

    #[test]
    fn new_label_sets_past_the_cap_fold_into_other() {
        let registry = Registry::default();
        for index in 0..(MAX_SERIES_PER_FAMILY + 20) {
            let name = format!("command_{index}");
            registry.observe(
                &INVOKE_DURATION,
                &[("command", name.as_str()), ("outcome", "ok")],
                0.01,
            );
        }
        let text = registry.render();
        let series = text
            .lines()
            .filter(|line| line.starts_with("marquee_invoke_duration_seconds_count"))
            .count();
        assert_eq!(series, MAX_SERIES_PER_FAMILY + 1);
        assert!(text.contains(
            "marquee_invoke_duration_seconds_count{command=\"other\",outcome=\"other\"} 20\n"
        ));
        assert!(text.contains("command=\"command_0\""));
    }
}
