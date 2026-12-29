//! Prometheus text format 0.0.4. All names, descriptions and label values
//! are fixed here, including on error paths. Prometheus supplies target labels.
use std::fmt::Write;
use std::sync::atomic::Ordering::Relaxed;

use super::traffic::{BOUNDS_MS, CLASSES, Traffic};
use crate::AppState;
use crate::readiness::Check;

fn family(out: &mut String, name: &str, kind: &str, help: &str) {
    writeln!(
        out,
        "# HELP fsync_{name} {help}\n# TYPE fsync_{name} {kind}"
    )
    .unwrap();
}

fn seconds(us: u64) -> f64 {
    us as f64 / 1_000_000.
}

pub(super) fn render(state: &AppState, traffic: &Traffic) -> String {
    let mut out = String::with_capacity(18 * 1024);
    let activity = state.activity();
    macro_rules! metric {
        ($kind:ident, $name:ident, $num:expr, $help:literal) => {{
            family(&mut out, stringify!($name), stringify!($kind), $help);
            writeln!(out, concat!("fsync_", stringify!($name), " {}"), $num).unwrap();
        }};
    }
    metric!(
        gauge,
        uptime_seconds,
        activity.uptime_secs,
        "Time since this API process started."
    );
    metric!(
        gauge,
        admitted,
        u8::from(state.serving()),
        "Whether this process admits requests. This does not probe storage."
    );
    metric!(
        gauge,
        worker_leader,
        u8::from(state.worker_leader()),
        "Whether this process runs periodic maintenance."
    );
    // Absent until something probes readiness, so an unprobed server is not an outage.
    if let Some((age, failed)) = state.readiness.last() {
        metric!(
            gauge,
            ready,
            u8::from(state.serving() && failed.is_none()),
            "Whether the latest readiness probe passed and this process admits requests."
        );
        metric!(
            gauge,
            readiness_age_seconds,
            age.as_secs_f64(),
            "Time since the latest readiness probe finished."
        );
        family(
            &mut out,
            "readiness_failing",
            "gauge",
            "Whether the latest readiness probe stopped at this check.",
        );
        for check in Check::ALL {
            writeln!(
                out,
                "fsync_readiness_failing{{check=\"{}\"}} {}",
                check.name(),
                u8::from(failed == Some(check))
            )
            .unwrap();
        }
    }
    if state.pools.enabled() {
        let (up, down) = state.pools.health();
        family(
            &mut out,
            "storage_pools",
            "gauge",
            "Named storage pools by the result of the last check from this process.",
        );
        for (health, count) in [("available", up), ("unavailable", down)] {
            writeln!(out, "fsync_storage_pools{{state=\"{health}\"}} {count}").unwrap();
        }
    }
    if state.cfg.cluster || activity.database.is_some() {
        metric!(
            counter,
            coordination_disconnects_total,
            activity.reconnects,
            "Interruptions of the database admission session."
        );
    }
    if state.cfg.cluster {
        metric!(
            counter,
            relay_polls_total,
            activity.relay_polls,
            "Successful polls for committed effects."
        );
        metric!(
            counter,
            relay_records_total,
            activity.relay_records,
            "Committed relay records processed."
        );
        metric!(
            gauge,
            relay_poll_interval_seconds,
            activity.relay_gap_ms as f64 / 1000.,
            "Time between the last two relay snapshots on the database clock."
        );
        metric!(
            counter,
            presence_dropped_total,
            activity.live_dropped,
            "Best-effort presence updates dropped."
        );
    }
    if let Some(s) = activity.uploads {
        metric!(
            gauge,
            upload_spool_reserved_bytes,
            s.bytes,
            "Upload spool space currently reserved."
        );
        metric!(
            gauge,
            upload_spool_capacity_bytes,
            s.capacity,
            "Configured upload spool budget."
        );
        metric!(gauge, uploads_active, s.active, "Admitted uploads.");
        metric!(gauge, uploads_limit, s.limit, "Maximum concurrent uploads.");
        metric!(
            gauge,
            uploads_waiting,
            s.waiting,
            "Uploads waiting for capacity."
        );
        metric!(
            gauge,
            uploads_draining,
            s.draining,
            "Declined requests still draining their bodies."
        );
        metric!(
            counter,
            uploads_declined_total,
            s.declined,
            "Upload admission refusals."
        );
        metric!(
            counter,
            object_upload_groups_total,
            s.objects.groups,
            "Object upload groups reaching intent preparation."
        );
        family(
            &mut out,
            "object_upload_seconds_total",
            "counter",
            "Cumulative object upload time per stage. Concurrent operations overlap.",
        );
        for (step, micros) in [
            ("wait", s.objects.wait_us),
            ("prepare", s.objects.prepare_us),
            ("put", s.objects.put_us),
            ("publish", s.objects.publish_us),
        ] {
            writeln!(
                out,
                "fsync_object_upload_seconds_total{{step=\"{step}\"}} {}",
                seconds(micros)
            )
            .unwrap();
        }
    }

    let stages = state.stages.activity();
    family(
        &mut out,
        "api_stage_operations_total",
        "counter",
        "Completed attempts at each API stage, including errors.",
    );
    for s in &stages {
        writeln!(
            out,
            "fsync_api_stage_operations_total{{step=\"{}\"}} {}",
            s.step, s.operations
        )
        .unwrap();
    }
    family(
        &mut out,
        "api_stage_seconds_total",
        "counter",
        "Cumulative API stage duration. Concurrent operations overlap.",
    );
    for s in stages {
        writeln!(
            out,
            "fsync_api_stage_seconds_total{{step=\"{}\"}} {}",
            s.step,
            seconds(s.elapsed_us)
        )
        .unwrap();
    }

    let rt = state.realtime.activity();
    metric!(
        gauge,
        realtime_connections,
        rt.connections,
        "In-use realtime connection slots including upgrades."
    );
    metric!(
        gauge,
        realtime_connections_limit,
        rt.connections_limit,
        "Maximum concurrent realtime connections."
    );
    metric!(
        counter,
        realtime_rejected_total,
        rt.connections_rejected,
        "Realtime upgrades rejected for lack of capacity."
    );
    metric!(
        counter,
        realtime_shed_total,
        rt.connections_shed,
        "Realtime connections closed under pressure."
    );
    metric!(
        gauge,
        realtime_subscriptions,
        rt.subscriptions,
        "Active realtime subscriptions."
    );
    metric!(
        gauge,
        realtime_subscriptions_limit,
        rt.subscriptions_limit,
        "Maximum total subscriptions."
    );
    metric!(
        gauge,
        realtime_queued_bytes,
        rt.queue_bytes,
        "Realtime payloads queued or being received."
    );
    metric!(
        gauge,
        realtime_queue_capacity_bytes,
        rt.queue_bytes_limit,
        "Realtime payload budget."
    );
    metric!(
        gauge,
        realtime_waiting,
        rt.queue_waiting,
        "Messages waiting for payload capacity."
    );

    if let Some(db) = &activity.database
        && state.cfg.foundationdb.enabled()
    {
        metric!(
            counter,
            foundationdb_write_attempts_total,
            db.attempts,
            "Metadata write transaction attempts."
        );
        metric!(
            counter,
            foundationdb_write_commits_total,
            db.commits,
            "Committed metadata write transactions."
        );
        metric!(
            counter,
            foundationdb_write_conflicts_total,
            db.conflicts,
            "Write attempts requiring a fresh snapshot."
        );
        metric!(
            counter,
            foundationdb_write_local_waits_total,
            db.local_waits,
            "Writes that waited for another write in this process. Not counted as attempts."
        );
        metric!(
            counter,
            foundationdb_write_errors_total,
            db.failures,
            "Storage failures excluding conflicts and rejected requests."
        );
        metric!(
            counter,
            foundationdb_write_interruptions_total,
            db.timeouts,
            "Interrupted writes including uncertain commit outcomes."
        );
        metric!(
            counter,
            foundationdb_traffic_commits_total,
            db.traffic_commits,
            "Confirmed writes debiting a shared traffic budget."
        );
        metric!(
            counter,
            foundationdb_traffic_grants_total,
            db.traffic_grants,
            "Requests allowed by shared traffic budgets."
        );
        metric!(
            counter,
            foundationdb_prepaid_grants_total,
            db.prepaid_grants,
            "Shared traffic grants covered by earlier debits."
        );
        metric!(
            counter,
            foundationdb_reclaimed_generations_total,
            db.reclaimed_generations,
            "Unpublished metadata generations reclaimed by maintenance."
        );
        metric!(
            counter,
            foundationdb_write_seconds_total,
            seconds(db.write_us),
            "Time spent on metadata write attempts."
        );
    } else if let Some(pg) = activity.database {
        metric!(
            gauge,
            postgres_pool_open,
            pg.open,
            "Open connections in the application pool."
        );
        metric!(
            gauge,
            postgres_pool_idle,
            pg.idle,
            "Idle application pool connections."
        );
        metric!(
            gauge,
            postgres_pool_capacity,
            pg.capacity,
            "Maximum application pool connections."
        );
        metric!(
            counter,
            postgres_pool_checkouts_total,
            pg.checkouts,
            "Pool checkouts."
        );
        metric!(
            counter,
            postgres_pool_timeouts_total,
            pg.timeouts,
            "Pool checkout timeouts."
        );
        metric!(
            counter,
            postgres_pool_wait_seconds_total,
            seconds(pg.pool_us),
            "Total time waiting for the pool."
        );
        metric!(
            counter,
            postgres_write_attempts_total,
            pg.attempts,
            "Write transaction attempts."
        );
        metric!(
            counter,
            postgres_write_commits_total,
            pg.commits,
            "Committed write transactions."
        );
        metric!(
            counter,
            postgres_write_errors_total,
            pg.failures,
            "Storage failures excluding intentional aborts and conflicts."
        );
        metric!(
            counter,
            postgres_write_conflicts_total,
            pg.conflicts,
            "Write transaction conflicts."
        );
        metric!(
            counter,
            postgres_write_retries_total,
            pg.retries,
            "Write retries after contention."
        );
        metric!(
            counter,
            postgres_write_seconds_total,
            seconds(pg.write_us),
            "Total time spent on write attempts."
        );
        metric!(
            counter,
            postgres_write_wait_seconds_total,
            seconds(pg.wait_us),
            "Total time queued for write retries."
        );
    }
    requests(&mut out, traffic);
    out
}

pub(super) fn requests(out: &mut String, traffic: &Traffic) {
    macro_rules! per_operation {
        ($kind:ident, $name:ident, $field:ident, $help:literal) => {{
            family(out, stringify!($name), stringify!($kind), $help);
            for (op, c) in traffic.groups() {
                writeln!(
                    out,
                    "fsync_{}{{operation=\"{op}\"}} {}",
                    stringify!($name),
                    c.$field.load(Relaxed)
                )
                .unwrap();
            }
        }};
    }
    per_operation!(
        gauge,
        http_in_flight,
        active,
        "Requests in progress including streaming responses."
    );
    per_operation!(
        counter,
        http_interrupted_total,
        interrupted,
        "Requests dropped before response completion including body errors."
    );
    per_operation!(
        counter,
        http_received_bytes_total,
        received,
        "HTTP request body bytes consumed."
    );
    per_operation!(
        counter,
        http_sent_bytes_total,
        sent,
        "HTTP response body bytes handed to the transport."
    );
    family(
        out,
        "http_responses_total",
        "counter",
        "HTTP responses by status class when headers are ready.",
    );
    for (op, c) in traffic.groups() {
        for (class, count) in CLASSES.iter().zip(&c.responses) {
            writeln!(
                out,
                "fsync_http_responses_total{{operation=\"{op}\",class=\"{class}\"}} {}",
                count.load(Relaxed)
            )
            .unwrap();
        }
    }

    family(
        out,
        "http_request_duration_seconds",
        "histogram",
        "Time to complete a response including streaming. Interrupted requests excluded.",
    );
    for (op, c) in traffic.groups() {
        let mut count = 0;
        for (i, bucket) in c.buckets.iter().enumerate() {
            count += bucket.load(Relaxed);
            let upper = match BOUNDS_MS.get(i) {
                Some(ms) => (*ms as f64 / 1000.).to_string(),
                None => "+Inf".to_owned(),
            };
            writeln!(out, "fsync_http_request_duration_seconds_bucket{{operation=\"{op}\",le=\"{upper}\"}} {count}").unwrap();
        }
        writeln!(
            out,
            "fsync_http_request_duration_seconds_sum{{operation=\"{op}\"}} {}",
            seconds(c.elapsed_us.load(Relaxed))
        )
        .unwrap();
        writeln!(
            out,
            "fsync_http_request_duration_seconds_count{{operation=\"{op}\"}} {count}"
        )
        .unwrap();
    }
}
