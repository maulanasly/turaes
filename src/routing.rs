//! Publishes the proxy's routing table from the database.

use std::collections::HashMap;

use turaes_core::db::Pool;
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

/// A hostname of an app, and where its requests go.
#[derive(Debug, Clone, PartialEq)]
pub struct HostRoute {
    /// Lowercase.
    pub host: String,
    /// Also set while parked.
    pub upstreams: Vec<Upstream>,
    /// Answer with the maintenance page instead.
    pub parked: Option<ParkedHost>,
}

/// Domains and aliases of every app that is placed somewhere, sorted. Both the
/// built-in proxy and the edges route by this list.
pub async fn host_routes(pool: &Pool) -> Result<Vec<HostRoute>> {
    // The active blue/green slot port, or the base port without slots. Workers
    // bind nothing and are never routed. A stop parks the host at once, before
    // a worker's agent reports it.
    let rows: Vec<(String, String, String, bool, String, i64)> = sqlx::query_as(
        "SELECT lower(h.domain), a.name, \
         CASE a.desired_state WHEN 'stopped' THEN 'stopped' ELSE a.status END, a.maintenance, \
         s.address, COALESCE(a.active_port, p.port) \
         FROM (SELECT id AS app_id, domain FROM applications \
               WHERE domain IS NOT NULL AND domain != '' \
               UNION SELECT application_id, domain FROM domains) h \
         JOIN applications a ON a.id = h.app_id \
         JOIN app_servers p ON p.application_id = a.id \
         JOIN servers s ON s.id = p.server_id \
         WHERE a.kind != 'worker' \
         ORDER BY 1, 5, 6",
    )
    .fetch_all(pool)
    .await?;
    let mut hosts: Vec<HostRoute> = Vec::new();
    for (host, app, status, maintenance, address, port) in rows {
        let upstream = Upstream {
            host: address,
            port: port as u16,
            tls: false,
        };
        match hosts.last_mut() {
            Some(last) if last.host == host => last.upstreams.push(upstream),
            _ => hosts.push(HostRoute {
                host,
                upstreams: vec![upstream],
                parked: parked_reason(&status, maintenance)
                    .map(|reason| ParkedHost { app, reason }),
            }),
        }
    }
    Ok(hosts)
}

/// Build the table a proxy serves from.
pub fn route_table(base_domain: &str, hosts: Vec<HostRoute>) -> RouteTable {
    let mut routes = HashMap::new();
    let mut parked = HashMap::new();
    for route in hosts {
        match route.parked {
            Some(reason) => {
                parked.insert(route.host, reason);
            }
            None => {
                routes.insert(route.host, route.upstreams);
            }
        }
    }
    RouteTable::new(base_domain, routes).with_parked(parked)
}

/// Rebuild and publish the proxy routing table from the database.
///
/// Routes each app's domain and the dashboard host to their loopback ports.
/// No-op when the proxy is disabled.
pub async fn refresh_proxy_routes(state: &AppState) -> Result<()> {
    let Some(router) = &state.proxy_router else {
        return Ok(());
    };
    let _guard = state.routes_lock().await;
    let mut hosts = host_routes(&state.pool).await?;
    if let Some(host) = state.cfg.dashboard_host() {
        let host = host.to_lowercase();
        // An app that claims the dashboard's name must not hide it.
        hosts.retain(|h| h.host != host);
        hosts.push(HostRoute {
            host,
            upstreams: vec![Upstream {
                host: "127.0.0.1".into(),
                port: state.cfg.server.port,
                tls: false,
            }],
            parked: None,
        });
    }
    router.publish_if_changed(route_table(&state.cfg.server.base_domain, hosts));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
