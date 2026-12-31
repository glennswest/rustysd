//! What `systemctl` and rustysd say to each other: one line of JSON for the
//! question, and one for the answer. See docs/protocols.md.

use serde::{Deserialize, Serialize};

pub const SOCKET: &str = "control.sock";
/// A question is no longer than this.
pub const LONGEST: usize = 256 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Request {
    /// `start`, `stop`, `restart`, `try-restart`, `reload`, `reload-or-restart`,
    /// `try-reload-or-restart`, `isolate`, `status`, `list`, `kill`,
    /// `reset-failed`, `daemon-reload`, `manager`, `times`, `log-flush`, `log-rotate` or
    /// `log-sync`.
    pub verb: String,
    pub units: Vec<String>,
    /// Do not wait for the jobs.
    pub no_block: bool,
    pub signal: i32,
    /// `main`, `control` or `all`.
    pub whom: String,
}

impl Request {
    pub fn new(verb: &str) -> Request {
        Request {
            verb: verb.to_string(),
            ..Request::default()
        }
    }

    /// Whether it changes nothing, so that anyone may ask.
    pub fn is_read_only(&self) -> bool {
        matches!(self.verb.as_str(), "status" | "list" | "manager" | "times")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Reply {
    /// Empty if all went well.
    pub error: String,
    /// The exit status of systemctl for the error.
    pub status: u8,
    pub units: Vec<Unit>,
    pub jobs: Vec<Job>,
    pub manager: Manager,
}

impl Reply {
    pub fn error(status: u8, text: impl Into<String>) -> Reply {
        Reply {
            error: text.into(),
            status,
            ..Reply::default()
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Job {
    pub unit: String,
    /// `done`, `failed`, `dependency`, `timeout`, `canceled`, `skipped` or `assert`.
    pub result: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Manager {
    pub version: String,
    /// `starting`, `running`, `degraded` or `stopping`.
    pub state: String,
    pub jobs: usize,
    pub failed: usize,
    pub units: usize,
    pub started: u64,
    /// Since the start of the machine: of rustysd, and when all was started, or 0.
    pub started_monotonic: u64,
    pub finished_monotonic: u64,
    pub pid: i32,
}

/// All that is known of a unit. Times are microseconds since 1970, and 0 is never.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Unit {
    pub name: String,
    pub description: String,
    pub documentation: Vec<String>,
    pub load: String,
    pub load_error: String,
    pub active: String,
    pub sub: String,
    pub result: String,
    pub path: String,
    pub drop_ins: Vec<String>,
    pub need_reload: bool,
    /// The kind of the job that is waiting or running, or nothing.
    pub job: String,

    pub active_enter: u64,
    pub active_exit: u64,
    pub inactive_enter: u64,
    pub inactive_exit: u64,
    pub active_enter_monotonic: u64,
    pub inactive_enter_monotonic: u64,
    pub inactive_exit_monotonic: u64,
    /// For `times`: the units that this one waits for in a start.
    pub follows: Vec<String>,
    /// The condition that was not met at the last start, and when that was.
    pub condition: String,
    pub condition_time: u64,

    pub service_type: String,
    pub main_pid: i32,
    pub main_name: String,
    pub main_exit_pid: i32,
    /// `exited`, `killed` or `dumped`.
    pub main_exit_kind: String,
    pub main_exit_number: i32,
    pub main_exit_text: String,
    pub main_start: u64,
    pub main_exit: u64,
    pub control_pid: i32,
    pub status_text: String,
    pub restarts: u32,
    pub invocation: String,
    pub group: String,
    pub processes: Vec<(i32, String)>,
    pub tasks: Option<u64>,
    pub tasks_max: Option<u64>,
    pub memory: Option<u64>,
    pub cpu: Option<u64>,

    pub triggers: Vec<String>,
    pub triggered_by: Vec<String>,
    /// Address and kind of each socket.
    pub listen: Vec<(String, String)>,
    pub accept: bool,
    pub accepted: u64,
    pub connected: u64,
    pub next: u64,
    pub last: u64,
    pub timer_spans: Vec<String>,

    pub wants: Vec<String>,
    pub requires: Vec<String>,
    pub requisite: Vec<String>,
    pub binds_to: Vec<String>,
    pub part_of: Vec<String>,
    pub conflicts: Vec<String>,
    pub before: Vec<String>,
    pub after: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_can_be_left_out() {
        let request: Request = serde_json::from_str(r#"{"verb":"list","new":1}"#).unwrap();
        assert_eq!(request, Request::new("list"));
        assert!(request.is_read_only());
        assert!(!Request::new("stop").is_read_only());
        let reply: Reply = serde_json::from_str("{}").unwrap();
        assert_eq!(reply, Reply::default());
    }
}
