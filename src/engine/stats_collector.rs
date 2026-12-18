//! Container stats collector module
//!
//! This module periodically collects resource statistics (CPU, memory, network)
//! from all running containers and updates Prometheus metrics with labels for
//! each app. It also saves aggregate stats to the database for dashboard charts.
//!
//! ## Stats Storage Architecture
//!
//! Stats are stored at three granularity levels:
//! - **Raw stats** (`stats_history`): 5-minute intervals, 7-day retention
//! - **Hourly aggregates** (`stats_hourly`): Hourly averages/max/min, 30-day retention
//! - **Daily aggregates** (`stats_daily`): Daily averages/max/min, 365-day retention
//!
//! The retention cleanup task runs hourly to:
//! 1. Aggregate raw stats into hourly buckets
//! 2. Aggregate hourly stats into daily buckets
//! 3. Delete old records based on retention policy

use crate::api::metrics::{
    set_container_cpu_percent, set_container_memory_bytes, set_container_memory_limit_bytes,
    set_container_network_rx_bytes, set_container_network_tx_bytes,
};
use crate::config::StatsRetentionConfig;
use crate::db::{
    Deployment, ManagedDatabase, Service, StatsRetention,
    StatsRetentionConfig as DbStatsRetentionConfig,
};
use crate::runtime::ContainerRuntime;
use sqlx::SqlitePool;
use std::sync::Arc;
use tokio::time::{interval, Duration};

/// Default interval for collecting container stats (in seconds)
const DEFAULT_STATS_INTERVAL_SECS: u64 = 15;

/// Interval for saving stats to the database (in seconds) - every 5 minutes
const STATS_HISTORY_INTERVAL_SECS: u64 = 300;

/// Maximum number of stats history records to keep (7 days at 5-minute intervals)
const MAX_STATS_HISTORY_RECORDS: i64 = 7 * 24 * 12;

/// Container stats collector that periodically fetches stats from running containers
/// and updates Prometheus gauges.
pub struct StatsCollector {
    runtime: Arc<dyn ContainerRuntime>,
    /// Interval between stats collection cycles
    interval_secs: u64,
}

impl StatsCollector {
    /// Create a new stats collector
    pub fn new(runtime: Arc<dyn ContainerRuntime>) -> Self {
        Self {
            runtime,
            interval_secs: DEFAULT_STATS_INTERVAL_SECS,
        }
    }

    /// Create a new stats collector with a custom interval
    pub fn with_interval(runtime: Arc<dyn ContainerRuntime>, interval_secs: u64) -> Self {
        Self {
            runtime,
            interval_secs,
        }
    }

    /// Run a single stats collection cycle
    pub async fn collect(&self) -> CollectionResult {
        let mut result = CollectionResult::default();

        // List all running rivetr containers
        let containers = match self.runtime.list_containers("rivetr-").await {
            Ok(containers) => containers,
            Err(e) => {
                tracing::warn!(error = %e, "Failed to list containers for stats collection");
                return result;
            }
        };

        // Filter to only running containers
        let running_containers: Vec<_> = containers
            .iter()
            .filter(|c| c.status.to_lowercase().contains("running"))
            .collect();

        result.containers_checked = running_containers.len();

        for container in running_containers {
            // Extract app name from container name (remove "rivetr-" prefix)
            let app_name = container
                .name
                .strip_prefix("rivetr-")
                .unwrap_or(&container.name);

            // Get stats for the container
            match self.runtime.stats(&container.id).await {
                Ok(stats) => {
                    // Update Prometheus gauges with app_name label
                    set_container_cpu_percent(app_name, stats.cpu_percent);
                    set_container_memory_bytes(app_name, stats.memory_usage);
                    set_container_memory_limit_bytes(app_name, stats.memory_limit);
                    set_container_network_rx_bytes(app_name, stats.network_rx);
                    set_container_network_tx_bytes(app_name, stats.network_tx);

                    result.successful += 1;

                    tracing::trace!(
                        app = %app_name,
                        cpu_percent = stats.cpu_percent,
                        memory_mb = stats.memory_usage / (1024 * 1024),
                        memory_limit_mb = stats.memory_limit / (1024 * 1024),
                        network_rx_kb = stats.network_rx / 1024,
                        network_tx_kb = stats.network_tx / 1024,
                        "Collected container stats"
                    );
                }
                Err(e) => {
                    result.failed += 1;
                    tracing::debug!(
                        container = %container.name,
                        error = %e,
                        "Failed to collect stats for container"
                    );
                }
            }
        }

        result
    }
}

/// Result of a stats collection cycle
#[derive(Debug, Default)]
pub struct CollectionResult {
    /// Number of containers checked
    pub containers_checked: usize,
    /// Number of successful stats collections
    pub successful: usize,
    /// Number of failed stats collections
    pub failed: usize,
}

/// Spawn the background stats collection task
pub fn spawn_stats_collector_task(runtime: Arc<dyn ContainerRuntime>) {
    spawn_stats_collector_task_with_interval(runtime, DEFAULT_STATS_INTERVAL_SECS);
}

/// Spawn the background stats collection task with a custom interval
pub fn spawn_stats_collector_task_with_interval(
    runtime: Arc<dyn ContainerRuntime>,
    interval_secs: u64,
) {
    tracing::info!(
        interval_secs = interval_secs,
        "Starting container stats collection task"
    );

    let collector = StatsCollector::with_interval(runtime, interval_secs);

    tokio::spawn(async move {
        // Wait a short time before the first collection to let containers start
        tokio::time::sleep(Duration::from_secs(5)).await;

        let mut tick = interval(Duration::from_secs(collector.interval_secs));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tick.tick().await;

            let Some(result) =
                crate::utils::supervise::guarded("stats_collect", collector.collect()).await
            else {
                continue;
            };

            if result.containers_checked > 0 {
                tracing::debug!(
                    containers = result.containers_checked,
                    successful = result.successful,
                    failed = result.failed,
                    "Stats collection cycle completed"
                );
            }
        }
    });
}

/// Spawn the stats history recording task that saves aggregate stats to the database
pub fn spawn_stats_history_task(db: SqlitePool, runtime: Arc<dyn ContainerRuntime>) {
    tracing::info!(
        interval_secs = STATS_HISTORY_INTERVAL_SECS,
        "Starting stats history recording task"
    );

    tokio::spawn(async move {
        // Wait before first record
        tokio::time::sleep(Duration::from_secs(10)).await;

        let mut tick = interval(Duration::from_secs(STATS_HISTORY_INTERVAL_SECS));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tick.tick().await;

            if let Some(Err(e)) = crate::utils::supervise::guarded(
                "stats_history",
                record_stats_snapshot(&db, &runtime),
            )
            .await
            {
                tracing::warn!(error = %e, "Failed to record stats snapshot");
            }
        }
    });
}

/// Record a snapshot of current system stats to the database
async fn record_stats_snapshot(
    db: &SqlitePool,
    runtime: &Arc<dyn ContainerRuntime>,
) -> anyhow::Result<()> {
    // Get running deployments count
    let running_deployments: Vec<Deployment> =
        sqlx::query_as("SELECT * FROM deployments WHERE status = 'running'")
            .fetch_all(db)
            .await?;

    let running_apps = running_deployments.len() as i64;

    // Get running databases count
    let running_databases: Vec<ManagedDatabase> =
        sqlx::query_as("SELECT * FROM databases WHERE status = 'running'")
            .fetch_all(db)
            .await?;

    let running_dbs = running_databases.len() as i64;

    // Get running services count
    let running_services: Vec<Service> =
        sqlx::query_as("SELECT * FROM services WHERE status = 'running'")
            .fetch_all(db)
            .await?;

    let running_svcs = running_services.len() as i64;

    // Collect aggregate stats from all running containers
    let mut total_cpu = 0.0;
    let mut total_memory_used: i64 = 0;

    // Stats from app deployments
    for deployment in &running_deployments {
        if let Some(container_id) = &deployment.container_id {
            if let Ok(stats) = runtime.stats(container_id).await {
                total_cpu += stats.cpu_percent;
                total_memory_used += stats.memory_usage as i64;
            }
        }
    }

    // Stats from databases
    for database in &running_databases {
        if let Some(container_id) = &database.container_id {
            if let Ok(stats) = runtime.stats(container_id).await {
                total_cpu += stats.cpu_percent;
                total_memory_used += stats.memory_usage as i64;
            }
        }
    }

    // Stats from services (Docker Compose)
    for service in &running_services {
        let project_name = service.compose_project_name();
        if let Ok(containers) = runtime.list_compose_containers(&project_name).await {
            for container in containers {
                if let Ok(stats) = runtime.stats(&container.id).await {
                    total_cpu += stats.cpu_percent;
                    total_memory_used += stats.memory_usage as i64;
                }
            }
        }
    }

    // Always use actual system RAM: container cgroup limits are not the server total.
    let total_memory_limit = get_system_memory() as i64;

    // Record host memory in use (total - available) so the chart matches the
    // live card and is not empty on a host with no Rivetr containers. Falls
    // back to the container sum where /proc/meminfo is unavailable.
    let host_memory_used = crate::api::system::get_host_memory().used_bytes as i64;
    if host_memory_used > 0 {
        total_memory_used = host_memory_used;
    }

    // Record the real host CPU utilization (/proc/stat delta, 0..=100) instead
    // of the noisy per-container sum, so the history chart matches the live card.
    // Falls back to the container sum on non-Linux dev machines.
    let cpu_percent = crate::api::system::get_host_cpu_percent()
        .await
        .unwrap_or(total_cpu);

    // Insert stats record
    sqlx::query(
        r#"
        INSERT INTO stats_history (cpu_percent, memory_used_bytes, memory_total_bytes, running_apps, running_databases, running_services)
        VALUES (?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(cpu_percent)
    .bind(total_memory_used)
    .bind(total_memory_limit)
    .bind(running_apps)
    .bind(running_dbs)
    .bind(running_svcs)
    .execute(db)
    .await?;

    // Clean up old records
    sqlx::query(
        r#"
        DELETE FROM stats_history WHERE id NOT IN (
            SELECT id FROM stats_history ORDER BY timestamp DESC LIMIT ?
        )
        "#,
    )
    .bind(MAX_STATS_HISTORY_RECORDS)
    .execute(db)
    .await?;

    tracing::debug!(
        cpu_percent = total_cpu,
        memory_mb = total_memory_used / (1024 * 1024),
        apps = running_apps,
        dbs = running_dbs,
        svcs = running_svcs,
        "Recorded stats snapshot"
    );

    Ok(())
}

/// Get system memory in bytes
fn get_system_memory() -> u64 {
    #[cfg(windows)]
    {
        use std::mem::MaybeUninit;

        #[repr(C)]
        struct MemoryStatusEx {
            dw_length: u32,
            dw_memory_load: u32,
            ull_total_phys: u64,
            ull_avail_phys: u64,
            ull_total_page_file: u64,
            ull_avail_page_file: u64,
            ull_total_virtual: u64,
            ull_avail_virtual: u64,
            ull_avail_extended_virtual: u64,
        }

        extern "system" {
            fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
        }

        let mut status: MaybeUninit<MemoryStatusEx> = MaybeUninit::uninit();
        unsafe {
            let ptr = status.as_mut_ptr();
            (*ptr).dw_length = std::mem::size_of::<MemoryStatusEx>() as u32;
            if GlobalMemoryStatusEx(ptr) != 0 {
                return (*ptr).ull_total_phys;
            }
        }
        0
    }

    #[cfg(unix)]
    {
        use std::fs;
        if let Ok(content) = fs::read_to_string("/proc/meminfo") {
            for line in content.lines() {
                if line.starts_with("MemTotal:") {
                    if let Some(kb_str) = line.split_whitespace().nth(1) {
                        if let Ok(kb) = kb_str.parse::<u64>() {
                            return kb * 1024;
                        }
                    }
                }
            }
        }
        0
    }

    #[cfg(not(any(windows, unix)))]
    {
        0
    }
}

/// Spawn the stats retention cleanup and aggregation task
///
/// This task runs at the configured interval (default: hourly) to:
/// 1. Aggregate raw stats into hourly buckets
/// 2. Aggregate hourly stats into daily buckets
/// 3. Delete old records based on retention policy
pub fn spawn_stats_retention_task(db: SqlitePool, config: StatsRetentionConfig) {
    if !config.enabled {
        tracing::info!("Stats retention task disabled");
        return;
    }

    tracing::info!(
        interval_secs = config.cleanup_interval_seconds,
        raw_retention_days = config.raw_retention_days,
        hourly_retention_days = config.hourly_retention_days,
        daily_retention_days = config.daily_retention_days,
        "Starting stats retention and aggregation task"
    );

    tokio::spawn(async move {
        // Wait a bit before first run to let the system stabilize
        tokio::time::sleep(Duration::from_secs(60)).await;

        let mut tick = interval(Duration::from_secs(config.cleanup_interval_seconds));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tick.tick().await;

            if let Some(Err(e)) = crate::utils::supervise::guarded(
                "stats_retention",
                run_stats_retention(&db, &config),
            )
            .await
            {
                tracing::warn!(error = %e, "Stats retention task failed");
            }
        }
    });
}

/// Run the stats retention cleanup and aggregation
async fn run_stats_retention(db: &SqlitePool, config: &StatsRetentionConfig) -> anyhow::Result<()> {
    let start = std::time::Instant::now();

    // First, aggregate raw stats into hourly buckets
    let hourly_aggregated = StatsRetention::aggregate_to_hourly(db).await.unwrap_or(0);

    // Then, aggregate hourly stats into daily buckets
    let daily_aggregated = StatsRetention::aggregate_to_daily(db).await.unwrap_or(0);

    // Convert config to db retention config
    let retention_config = DbStatsRetentionConfig {
        raw_retention_days: config.raw_retention_days,
        hourly_retention_days: config.hourly_retention_days,
        daily_retention_days: config.daily_retention_days,
    };

    // Finally, cleanup old records
    let (raw_deleted, hourly_deleted, daily_deleted) =
        StatsRetention::run_cleanup(db, &retention_config).await?;

    let elapsed = start.elapsed();

    // Only log if something was done
    if hourly_aggregated > 0
        || daily_aggregated > 0
        || raw_deleted > 0
        || hourly_deleted > 0
        || daily_deleted > 0
    {
        tracing::info!(
            hourly_aggregated = hourly_aggregated,
            daily_aggregated = daily_aggregated,
            raw_deleted = raw_deleted,
            hourly_deleted = hourly_deleted,
            daily_deleted = daily_deleted,
            elapsed_ms = elapsed.as_millis(),
            "Stats retention task completed"
        );
    } else {
        tracing::debug!(
            elapsed_ms = elapsed.as_millis(),
            "Stats retention task completed (no changes)"
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_collection_result_default() {
        let result = CollectionResult::default();
        assert_eq!(result.containers_checked, 0);
        assert_eq!(result.successful, 0);
        assert_eq!(result.failed, 0);
    }

    #[test]
    fn test_stats_collector_interval() {
        use crate::runtime::NoopRuntime;

        let runtime: Arc<dyn ContainerRuntime> = Arc::new(NoopRuntime);
        let collector = StatsCollector::with_interval(runtime, 30);
        assert_eq!(collector.interval_secs, 30);
    }
}
