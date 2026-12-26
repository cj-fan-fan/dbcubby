//! Updates from inside the app (1.18.0), and the project's public pages.

pub mod commands;
pub mod config;
pub mod fetch;
#[cfg(all(test, unix))]
mod fetch_tests;
#[cfg(any(target_os = "macos", windows))]
mod hold;
#[cfg(test)]
mod kind;
#[cfg(target_os = "macos")]
pub mod mac;
#[cfg(all(test, target_os = "macos"))]
mod mac_tests;
pub mod notes;
pub mod pending;
pub mod prefs;
pub mod problem;
pub mod proxy;
pub mod site;
pub mod state;
#[cfg(all(test, unix))]
mod state_tests;
#[cfg(all(test, unix))]
mod test_server;
pub mod verify;
#[cfg(test)]
mod verify_tests;
#[cfg(windows)]
pub mod win;

/// How this system puts a new version in place.
fn installer(app: &tauri::AppHandle, data_dir: &std::path::Path) -> Box<dyn state::Installer> {
    #[cfg(target_os = "macos")]
    return Box::new(mac::Mac::new(data_dir, &app.config().identifier));
    #[cfg(windows)]
    return Box::new(win::Win::new(data_dir, &app.package_info().name));
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (app, data_dir);
        Box::new(Nowhere)
    }
}

/// Systems DBCubby has no packages for (CI).
#[cfg(not(any(target_os = "macos", windows)))]
struct Nowhere;

#[cfg(not(any(target_os = "macos", windows)))]
impl state::Installer for Nowhere {
    fn blocked(&self, _: &verify::Release) -> Option<problem::Problem> {
        Some(problem::Problem::Place(problem::Place::NoBundle))
    }
    fn prepare(&self, _: &verify::Release, _: &[u8]) -> Result<(), problem::Problem> {
        Err(problem::Problem::Place(problem::Place::NoBundle))
    }
    fn put_back(&self) {}
    fn install(&self, _: &verify::Release) -> Result<(), problem::Problem> {
        Err(problem::Problem::Place(problem::Place::NoBundle))
    }
    fn clean(&self) {}
}
