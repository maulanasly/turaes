//! Publishes the proxy's routing table from the database.

use std::collections::HashMap;

use turaes_core::Result;
use turaes_proxy::{ParkedHost, ParkedReason, RouteTable, Upstream};

use crate::state::AppState;

/// Parked reason for an application status. Anything else routes normally —
/// notably `deploying` (the old slot still serves until cutover) and
/// `unknown` (transient probe state that must not flap live traffic).
/// The explicit maintenance flag wins over every status.
fn parked_reason(status: &str, maintenance: bool) -> Option<ParkedReason> {
    if maintenance {
        return Some(ParkedReason::Maintenance);
    }
    match status {
        "stopped" => Some(ParkedReason::Stopped),
        "failed" | "unhealthy" => Some(ParkedReason::Unhealthy),
        _ => None,
    }
}

/// Split hostnames into live routes vs parked maintenance entries.
/// Pure so the partition is unit-tested; only hosts with placed upstreams
/// are considered (workers and undeployed apps keep their 404).
fn partition_hosts(
    status_by_app: &HashMap<String, (String, String, bool)>,
    by_app: &HashMap<String, Vec<Upstream>>,
    hostnames: &[(String, String)],
) -> (HashMap<String, Vec<Upstream>>, HashMap<String, ParkedHost>) {
    let mut routes: HashMap<String, Vec<Upstream>> = HashMap::new();
    let mut parked: HashMap<String, ParkedHost> = HashMap::new();
    for (app_id, domain) in hostnames {
        let Some(ups) = by_app.get(app_id) else {
            continue;
        };
        let host = domain.to_lowercase();
        match status_by_app
            .get(app_id)
            .and_then(|(_, status, maintenance)| parked_reason(status, *maintenance))
        {
            Some(reason) => {
                let app = status_by_app
                    .get(app_id)
                    .map(|(name, _, _)| name.clone())
                    .unwrap_or_default();
                parked.insert(host, ParkedHost { app, reason });
            }
            None => {
                routes.entry(host).or_default().extend(ups.iter().cloned());
            }
        }
    }
    (routes, parked)
}

/// Rebuild and publish the proxy routing table from the database.
///
/// Routes each app's domain and the dashboard host to their loopback ports.
/// No-op when the proxy is disabled.
pub async fn refresh_proxy_routes(state: &AppState) -> Result<()> {
    let Some(router) = &state.proxy_router else {
        return Ok(());
    };

    // Placements (replicas) joined with their server address.
    // Route to the active blue/green slot port (falls back to the base port).
    // Workers bind nothing and are never routed.
    let placements: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT p.application_id, s.address, COALESCE(a.active_port, p.port) AS port \
         FROM app_servers p \
         JOIN servers s ON s.id = p.server_id \
         JOIN applications a ON a.id = p.application_id \
         WHERE a.kind != 'worker'",
    )
    .fetch_all(&state.pool)
    .await?;
    let mut by_app: HashMap<String, Vec<Upstream>> = HashMap::new();
    for (app_id, address, port) in placements {
        by_app.entry(app_id).or_default().push(Upstream {
            host: address,
            port: port as u16,
            tls: false,
        });
    }

    // App name + status + maintenance flag per id; parked hosts name the
    // application, not the host.
    let status_rows: Vec<(String, String, String, bool)> =
        // A stop parks the host at once, before a worker's agent reports it.
        sqlx::query_as(
            "SELECT id, name, CASE desired_state WHEN 'stopped' THEN 'stopped' ELSE status END, \
             maintenance FROM applications",
        )
        .fetch_all(&state.pool)
        .await?;
    let status_by_app: HashMap<String, (String, String, bool)> = status_rows
        .into_iter()
        .map(|(id, name, status, maintenance)| (id, (name, status, maintenance)))
        .collect();

    // Primary domain per app.
    let mut hostnames: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, domain FROM applications WHERE domain IS NOT NULL AND domain != ''",
    )
    .fetch_all(&state.pool)
    .await?;

    // Domain aliases.
    let mut aliases: Vec<(String, String)> =
        sqlx::query_as("SELECT application_id, domain FROM domains")
            .fetch_all(&state.pool)
            .await?;
    hostnames.append(&mut aliases);

    // Split into live routes vs parked maintenance entries by status.
    let (mut routes, parked) = partition_hosts(&status_by_app, &by_app, &hostnames);

    if let Some(host) = state.cfg.dashboard_host() {
        routes
            .entry(host.to_lowercase())
            .or_default()
            .push(Upstream {
                host: "127.0.0.1".into(),
                port: state.cfg.server.port,
                tls: false,
            });
    }

    router.publish_if_changed(
        RouteTable::new(state.cfg.server.base_domain.clone(), routes).with_parked(parked),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upstream(port: u16) -> Upstream {
        Upstream {
            host: "127.0.0.1".into(),
            port,
            tls: false,
        }
    }

    #[test]
    fn parked_reason_covers_non_routable_statuses() {
        assert_eq!(parked_reason("stopped", false), Some(ParkedReason::Stopped));
        assert_eq!(
            parked_reason("failed", false),
            Some(ParkedReason::Unhealthy)
        );
        assert_eq!(
            parked_reason("unhealthy", false),
            Some(ParkedReason::Unhealthy)
        );
        // Deploying keeps the old slot live; unknown is transient — both route.
        assert_eq!(parked_reason("running", false), None);
        assert_eq!(parked_reason("deploying", false), None);
        assert_eq!(parked_reason("unknown", false), None);
        // The explicit flag wins over every status, including running.
        assert_eq!(
            parked_reason("running", true),
            Some(ParkedReason::Maintenance)
        );
        assert_eq!(
            parked_reason("deploying", true),
            Some(ParkedReason::Maintenance)
        );
    }

    #[test]
    fn partition_hosts_parks_by_status_not_by_absence() {
        let mut status_by_app = HashMap::new();
        status_by_app.insert("a".into(), ("web".into(), "running".into(), false));
        status_by_app.insert("b".into(), ("old".into(), "stopped".into(), false));
        status_by_app.insert("c".into(), ("sick".into(), "unhealthy".into(), false));
        status_by_app.insert("m".into(), ("held".into(), "running".into(), true));
        status_by_app.insert("w".into(), ("bg".into(), "stopped".into(), false));
        let mut by_app = HashMap::new();
        by_app.insert("a".into(), vec![upstream(8000)]);
        by_app.insert("b".into(), vec![upstream(8100)]);
        by_app.insert("c".into(), vec![upstream(8200)]);
        by_app.insert("m".into(), vec![upstream(8300)]);
        // Worker `w` has a domain but no placements: neither routed nor parked.
        let hostnames = vec![
            ("a".into(), "web.test".into()),
            ("b".into(), "old.test".into()),
            ("c".into(), "sick.test".into()),
            ("c".into(), "alias.test".into()),
            ("m".into(), "held.test".into()),
            ("w".into(), "bg.test".into()),
            ("ghost".into(), "ghost.test".into()),
        ];
        let (routes, parked) = partition_hosts(&status_by_app, &by_app, &hostnames);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes["web.test"][0].port, 8000);
        assert_eq!(parked.len(), 4);
        assert_eq!(parked["old.test"].app, "old");
        assert_eq!(parked["old.test"].reason, ParkedReason::Stopped);
        assert_eq!(parked["sick.test"].reason, ParkedReason::Unhealthy);
        assert_eq!(parked["alias.test"].app, "sick");
        assert_eq!(parked["held.test"].reason, ParkedReason::Maintenance);
        assert!(!parked.contains_key("bg.test"));
        assert!(!routes.contains_key("ghost.test"));
    }
}
