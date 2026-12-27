use std::sync::LazyLock;

use chrono::Local;

/// Set to `true`, the console also gets what is only useful to find a problem.
const ENV_LOG_DEBUG: &str = "REDSEAT_LOG_DEBUG";

static DEBUG: LazyLock<bool> = LazyLock::new(|| {
    std::env::var(ENV_LOG_DEBUG)
        .ok()
        .and_then(|val| val.parse::<bool>().ok())
        .unwrap_or(false)
});

/// Whether the debug logging is on, read once.
pub fn debug_enabled() -> bool {
    *DEBUG
}

pub enum LogServiceType {
    Register,
    LibraryCreation,
    Database,
    Scoket,
    Plugin,
    Scheduler,
    Source,
    Other,
}
impl LogServiceType {
    fn as_str(&self) -> &'static str {
        match self {
            LogServiceType::Register => "REGISTER",
            LogServiceType::LibraryCreation => "LIRARY_CREATION",
            LogServiceType::Database => "DATABASE",
            LogServiceType::Scoket => "SOCKET",
            LogServiceType::Plugin => "PLUGIN",
            LogServiceType::Source => "SOURCE",
            LogServiceType::Scheduler => "SCHEDULER",
            LogServiceType::Other => "OTHER",
        }
    }
}

/// Logged only with the debug logging on.
pub fn log_debug(service: LogServiceType, message: String) {
    if !debug_enabled() {
        return;
    }
    println!(
        "{} - DEBUG - {} - {}",
        Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
        service.as_str(),
        message
    )
}

pub fn log_info(service: LogServiceType, message: String) {
    println!(
        "{} - {} - {}",
        Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
        service.as_str(),
        message
    )
}

pub fn log_error(service: LogServiceType, message: String) {
    println!(
        "{} - ERROR - {} - {}",
        Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
        service.as_str(),
        message
    )
}

pub fn log_warn(service: LogServiceType, message: String) {
    println!(
        "{} - WARN - {} - {}",
        Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
        service.as_str(),
        message
    )
}
