use anyhow::{Context, Result};
use log::{LevelFilter, Log, Metadata, Record};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use time::format_description::BorrowedFormatItem;
use time::macros::format_description;
use time::{Duration, OffsetDateTime, PrimitiveDateTime};

use crate::config::ConfigManager;

const LOG_ROTATION_AGE: Duration = Duration::weeks(1);
const MAX_ROTATED_LOGS: u32 = 4;
const LOG_FILE_TIMESTAMP: &[BorrowedFormatItem<'_>] =
    format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");

struct StdoutAndFileLogger {
    stdout_logger: env_logger::Logger,
}

impl Log for StdoutAndFileLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        self.stdout_logger.enabled(metadata)
    }

    fn log(&self, record: &Record) {
        let is_wanted = self.stdout_logger.matches(record);
        if !is_wanted {
            return;
        }
        self.stdout_logger.log(record);
        log_to_file(&format!("[{:5}] {}", record.level(), record.args())).ok();
    }

    fn flush(&self) {
        self.stdout_logger.flush();
    }
}

fn now_local() -> PrimitiveDateTime {
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    PrimitiveDateTime::new(now.date(), now.time())
}

fn now_local_formatted(format: &[BorrowedFormatItem<'_>]) -> String {
    now_local().format(format).unwrap_or_default()
}

pub fn init_logger() -> Result<()> {
    ConfigManager::ensure_config_dir()?;

    let default_level = std::env::var("RUST_LOG")
        .ok()
        .and_then(|s| s.parse::<LevelFilter>().ok())
        .unwrap_or(LevelFilter::Info);

    let stdout_logger = env_logger::Builder::from_default_env()
        .format(|buf, record| {
            writeln!(
                buf,
                "{} [{:5}] {}",
                now_local_formatted(format_description!("[hour]:[minute]:[second]")),
                record.level(),
                record.args()
            )
        })
        .filter_level(default_level)
        .target(env_logger::Target::Stdout)
        .build();
    let max_level = stdout_logger.filter();

    let logger_is_installed =
        log::set_boxed_logger(Box::new(StdoutAndFileLogger { stdout_logger })).is_ok();
    if logger_is_installed {
        log::set_max_level(max_level);
    }

    Ok(())
}

/// Call only while holding the run lock: two runs rotating at once lose old logs.
pub fn rotate_log_of_locked_run() {
    if let Err(error) = rotate_log_if_due() {
        log::warn!("Log rotation failed: {error:#}");
    }
}

fn log_to_file(message: &str) -> Result<()> {
    let log_path = ConfigManager::log_file_path()?;

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("Failed to open log file: {}", log_path.display()))?;

    writeln!(
        file,
        "[{}] {}",
        now_local_formatted(LOG_FILE_TIMESTAMP),
        message
    )?;

    Ok(())
}

fn get_rotated_log_path(log_path: &Path, generation: u32) -> PathBuf {
    log_path.with_extension(format!("log.{generation}"))
}

fn read_log_start(log_path: &Path) -> Option<PrimitiveDateTime> {
    let file = File::open(log_path).ok()?;
    let mut first_line = Vec::new();
    BufReader::new(file)
        .read_until(b'\n', &mut first_line)
        .ok()?;
    let first_line = String::from_utf8_lossy(&first_line);
    let timestamp = first_line
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .map(|(timestamp, _)| timestamp)?;
    PrimitiveDateTime::parse(timestamp, LOG_FILE_TIMESTAMP).ok()
}

fn is_rotation_due(log_path: &Path) -> Result<bool> {
    let log_exists = log_path.exists();
    if !log_exists {
        return Ok(false);
    }
    let log_is_empty = std::fs::metadata(log_path)?.len() == 0;
    if log_is_empty {
        return Ok(false);
    }
    let Some(log_start) = read_log_start(log_path) else {
        return Ok(true);
    };
    let log_age = now_local() - log_start;
    Ok(log_age >= LOG_ROTATION_AGE)
}

fn rotate_log_if_due() -> Result<()> {
    let log_path = ConfigManager::log_file_path()?;
    let rotation_is_due = is_rotation_due(&log_path)?;
    if !rotation_is_due {
        return Ok(());
    }

    let oldest_log_path = get_rotated_log_path(&log_path, MAX_ROTATED_LOGS);
    if oldest_log_path.exists() {
        std::fs::remove_file(&oldest_log_path)?;
    }
    for generation in (1..MAX_ROTATED_LOGS).rev() {
        let rotated_log_path = get_rotated_log_path(&log_path, generation);
        if rotated_log_path.exists() {
            std::fs::rename(
                &rotated_log_path,
                get_rotated_log_path(&log_path, generation + 1),
            )?;
        }
    }
    let newest_rotated_log_path = get_rotated_log_path(&log_path, 1);
    std::fs::rename(&log_path, &newest_rotated_log_path)?;

    log_to_file(&format!(
        "[{:5}] Log file rotated to {}",
        log::Level::Info,
        newest_rotated_log_path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    #[serial]
    fn test_init_logger_succeeds() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("CLAUDE_CODE_SYNC_CONFIG_DIR", temp_dir.path());
        let result = init_logger();
        std::env::remove_var("CLAUDE_CODE_SYNC_CONFIG_DIR");
        assert!(result.is_ok());
    }

    #[test]
    #[serial]
    fn test_log_to_file() -> Result<()> {
        let temp_dir = tempfile::TempDir::new()?;
        std::env::set_var("CLAUDE_CODE_SYNC_CONFIG_DIR", temp_dir.path());

        ConfigManager::ensure_config_dir()?;

        log_to_file("Test log message")?;

        let log_path = ConfigManager::log_file_path()?;
        assert!(log_path.exists());

        let contents = std::fs::read_to_string(&log_path)?;
        assert!(contents.contains("Test log message"));

        std::env::remove_var("CLAUDE_CODE_SYNC_CONFIG_DIR");

        Ok(())
    }

    fn write_log_started_days_ago(log_path: &Path, days: i64) -> Result<()> {
        let log_start = now_local() - Duration::days(days);
        let first_line = format!(
            "[{}] [INFO ] first record\n",
            log_start.format(LOG_FILE_TIMESTAMP)?
        );
        std::fs::write(log_path, first_line)?;
        Ok(())
    }

    #[test]
    #[serial]
    fn a_week_old_log_is_rotated_and_the_rotation_reaches_the_new_log() -> Result<()> {
        let temp_dir = tempfile::TempDir::new()?;
        std::env::set_var("CLAUDE_CODE_SYNC_CONFIG_DIR", temp_dir.path());
        ConfigManager::ensure_config_dir()?;
        let log_path = ConfigManager::log_file_path()?;
        write_log_started_days_ago(&log_path, 7)?;

        rotate_log_of_locked_run();

        let rotated = std::fs::read_to_string(get_rotated_log_path(&log_path, 1))?;
        let current = std::fs::read_to_string(&log_path)?;
        std::env::remove_var("CLAUDE_CODE_SYNC_CONFIG_DIR");
        assert!(rotated.contains("first record"), "{rotated}");
        assert!(!current.contains("first record"), "{current}");
        assert!(current.contains("Log file rotated to"), "{current}");
        Ok(())
    }

    #[test]
    #[serial]
    fn rotation_keeps_four_old_logs_and_deletes_the_oldest() -> Result<()> {
        let temp_dir = tempfile::TempDir::new()?;
        std::env::set_var("CLAUDE_CODE_SYNC_CONFIG_DIR", temp_dir.path());
        ConfigManager::ensure_config_dir()?;
        let log_path = ConfigManager::log_file_path()?;
        write_log_started_days_ago(&log_path, 8)?;
        for generation in 1..=MAX_ROTATED_LOGS {
            std::fs::write(
                get_rotated_log_path(&log_path, generation),
                format!("generation {generation}"),
            )?;
        }

        rotate_log_if_due()?;

        let read_generation = |generation| {
            std::fs::read_to_string(get_rotated_log_path(&log_path, generation)).unwrap()
        };
        assert!(read_generation(1).contains("first record"));
        assert_eq!(read_generation(2), "generation 1");
        assert_eq!(read_generation(3), "generation 2");
        assert_eq!(read_generation(4), "generation 3");
        assert!(!get_rotated_log_path(&log_path, 5).exists());
        std::env::remove_var("CLAUDE_CODE_SYNC_CONFIG_DIR");
        Ok(())
    }
}
