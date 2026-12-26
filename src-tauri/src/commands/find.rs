//! Find in Database (1.17.0): start and stop. Progress and results go to the window as
//! `find-progress` events and stay there, in memory only.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager, State};

use crate::error::DbResult;
use crate::find;
use crate::state::AppState;

pub const EVENT_FIND: &str = "find-progress";

/// Running searches: job → stop flag. A new search stops the others.
#[derive(Default)]
pub struct FindJobs(Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>);

#[tauri::command]
pub async fn find_start(app: AppHandle, jobs: State<'_, FindJobs>, req: find::Request) -> DbResult<String> {
    find::check(&req)?;
    let job = uuid::Uuid::new_v4().to_string();
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut map = jobs.0.lock().unwrap_or_else(|e| e.into_inner());
        for c in map.values() {
            c.store(true, Ordering::Relaxed);
        }
        map.insert(job.clone(), cancel.clone());
    }
    let map = jobs.0.clone();
    let (app2, job2) = (app.clone(), job.clone());
    crate::i18n::spawn(async move {
        let state = app2.state::<AppState>();
        let (emit_app, j) = (app2.clone(), job2.clone());
        let emit = move |e: find::Event| {
            let _ = emit_app.emit(EVENT_FIND, serde_json::json!({"job": j, "event": e}));
        };
        find::run(&state, req, &cancel, &emit).await;
        map.lock().unwrap_or_else(|e| e.into_inner()).remove(&job2);
    });
    Ok(job)
}

/// Stops a search and returns once it has ended (statements cancelled, connections closed),
/// or after 5 seconds.
#[tauri::command]
pub async fn find_stop(jobs: State<'_, FindJobs>, job: String) -> DbResult<()> {
    let flag = jobs.0.lock().unwrap_or_else(|e| e.into_inner()).get(&job).cloned();
    let Some(flag) = flag else { return Ok(()) };
    flag.store(true, Ordering::Relaxed);
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(5) && jobs.0.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&job) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}
