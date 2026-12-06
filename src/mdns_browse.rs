//! Generic mDNS browse loop used by Cast and speaker discovery.
//!
//! One daemon serves every browse for the life of the process: starting one per browse cost a
//! thread, sockets and a blocking shutdown each time. A service type is browsed by one caller
//! at a time, since the daemon keeps a single listener per type.

use anyhow::{Context, Result};
use mdns_sd::{ResolvedService, ServiceDaemon};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::warn;

/// The shared daemon, started on first use (and again if starting failed).
fn daemon() -> Result<ServiceDaemon> {
    static DAEMON: Mutex<Option<ServiceDaemon>> = Mutex::new(None);
    let mut slot = DAEMON.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(daemon) = slot.as_ref() {
        return Ok(daemon.clone());
    }
    let daemon = ServiceDaemon::new().context("create mDNS daemon")?;
    *slot = Some(daemon.clone());
    Ok(daemon)
}

/// The lock that keeps browses of `service_type` one at a time.
fn type_lock(service_type: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: Mutex<Option<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = Mutex::new(None);
    let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks
        .get_or_insert_with(HashMap::new)
        .entry(service_type.to_string())
        .or_default()
        .clone()
}

pub async fn browse_mdns_resolved(
    service_type: &str,
    timeout: Duration,
) -> Result<Vec<ResolvedService>> {
    let lock = type_lock(service_type);
    let _browsing = lock.lock().await;
    let mdns = daemon()?;
    let receiver = mdns
        .browse(service_type)
        .with_context(|| format!("browse {service_type}"))?;

    let mut pending: HashMap<String, ResolvedService> = HashMap::new();
    let deadline = tokio::time::Instant::now() + timeout;

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }

        let event = match tokio::time::timeout(remaining, receiver.recv_async()).await {
            Ok(Ok(event)) => event,
            Ok(Err(e)) => {
                warn!(error = %e, "mdns browse channel closed");
                break;
            }
            Err(_) => break,
        };

        match event {
            mdns_sd::ServiceEvent::ServiceResolved(resolved) => {
                pending.insert(resolved.get_fullname().to_string(), *resolved);
            }
            mdns_sd::ServiceEvent::ServiceRemoved(_, fullname) => {
                pending.remove(&fullname);
            }
            _ => {}
        }
    }

    let list: Vec<ResolvedService> = pending.into_values().collect();
    if let Err(e) = mdns.stop_browse(service_type) {
        warn!(service_type, error = %e, "mdns stop browse failed");
    }
    drop(receiver);
    Ok(list)
}

/// Prefer IPv4 from resolved addresses; fall back to hostname without trailing dot.
pub fn resolved_primary_host(service: &ResolvedService) -> String {
    service
        .get_addresses_v4()
        .into_iter()
        .next()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| service.get_hostname().trim_end_matches('.').to_string())
}

pub fn resolved_property_str(service: &ResolvedService, key: &str) -> Option<String> {
    service
        .get_properties()
        .get(key)
        .map(|v| v.val_str().to_string())
}
