//! System-level API endpoints for dashboard statistics.
//!
//! Provides aggregate system stats, disk stats, recent events, and instance backup/restore.

mod backup;
mod cleanup;
mod health;
mod updates;

// Re-export everything callers need
pub use backup::{
    create_backup, create_backup_schedule, create_full_backup, delete_backup,
    delete_backup_schedule, download_backup, list_backup_schedules, list_backups, restore_backup,
    run_backup_schedule, toggle_backup_schedule, upload_backup_to_s3,
};
pub use cleanup::run_docker_cleanup;
pub use health::{
    get_detailed_health, get_disk_stats, get_host_cpu_percent, get_host_memory, get_recent_events,
    get_resource_stats, get_stats_history, get_stats_summary, get_system_stats,
};
pub use updates::{apply_update, check_for_updates, download_update, get_version_info};
