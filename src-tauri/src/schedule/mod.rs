//! Scheduled tasks (1.6.0): backups, scripts and query exports that run on a schedule while
//! the app is open (closing the window keeps it in the Dock when tasks are enabled). Nothing
//! is registered with the system (no launchd job, no helper process).
//!
//! - `time`   — civil dates, the Mac's time zone, local time → instant across DST changes
//! - `cron`   — cron expressions; daily / weekly / monthly compile to the same form
//! - `plan`   — schedules: next run, upcoming runs, missed runs (pure, fake-clock tests)
//! - `files`  — file name templates and the retention policy
//! - `model`  — tasks (`schedules.json`), states and run records (`schedules/<id>.json`)
//! - `run`    — running one task through the existing dump / export / SQL file code
//! - `engine` — the timer loop: sleeps until the next run, one run per task at a time

pub mod cron;
pub mod engine;
pub mod files;
pub mod model;
pub mod plan;
pub mod run;
pub mod time;
