//! What the app knows about updates while it runs (1.18.0): looks once a day, downloads when
//! asked, keeps the package in memory until it is installed. Nothing here draws or asks; the
//! window reads [`View`] and calls the commands (`commands.rs`).
//!
//! `Idle → Downloading → Ready → Preparing → Prepared → Installing`. A failure goes one step back
//! and leaves its [`Problem`]; the package stays, so trying again doesn't download again.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::Serialize;

use super::config::Source;
use super::notes::{self, Line};
use super::prefs::{self, Installing, Store};
use super::problem::Problem;
use super::verify::{self, Release, Target, Version};
use super::{fetch, proxy};
use crate::error::DbResult;

/// Where `latest.json` is, below the repository: GitHub sends it on to the newest version's.
const LATEST: &str = "releases/latest/download/latest.json";
/// After the window shows.
const FIRST: Duration = Duration::from_secs(10);
/// How often it is looked whether a day has passed. Short, because this clock stops while the
/// computer sleeps and the day's doesn't.
const LOOK: Duration = Duration::from_secs(15 * 60);
/// After a check that reached nobody.
const RETRY: i64 = 3600 * 1000;

/// What putting a new version in place takes on this system (`mac.rs`, `win.rs`).
pub trait Installer: Send + Sync {
    /// Why this copy can't be updated where it is. Asked before anything is downloaded.
    fn blocked(&self, release: &Release) -> Option<Problem>;
    /// Unpacks or writes the package next to the app and checks what is in it. Nothing of the
    /// app itself is touched.
    fn prepare(&self, release: &Release, package: &[u8]) -> Result<(), Problem>;
    /// Removes what `prepare` made.
    fn put_back(&self);
    /// Puts the new version in place, or starts what does, and sees to it that it opens once this
    /// process has ended. After an error the app is as it was.
    fn install(&self, release: &Release) -> Result<(), Problem>;
    /// What became of the installation the last run started, as far as the installer left word.
    fn last_failure(&self) -> Option<String> {
        None
    }
    /// Removes what earlier updates left behind; its own files only.
    fn clean(&self);
}

/// What the rest of the world gives; tests give their own.
pub struct Env {
    /// Whether this build has a key.
    pub enabled: bool,
    pub version: String,
    pub target: Target,
    pub system: String,
    /// The system's name before the number a version needs: `macOS `, `Windows `.
    pub system_name: &'static str,
    pub source: Box<dyn Fn() -> Source + Send + Sync>,
    pub proxy: Box<dyn Fn() -> proxy::Settings + Send + Sync>,
    pub now: Box<dyn Fn() -> i64 + Send + Sync>,
    pub changed: Box<dyn Fn() + Send + Sync>,
    pub installer: Box<dyn Installer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    Idle,
    Checking,
    Downloading,
    Ready,
    Preparing,
    Prepared,
    Installing,
}

struct Now {
    phase: Phase,
    found: Option<Release>,
    /// 这次先不装.
    put_off: Option<Version>,
    /// The last check somebody asked for found nothing newer: what GitHub says is the newest.
    latest: Option<Latest>,
    problem: Option<Problem>,
    blocked: Option<Problem>,
    got: u64,
    package: Option<Arc<Vec<u8>>>,
    cancel: Option<Arc<tokio::sync::Notify>>,
    /// Don't try by itself before this.
    retry_at: Option<i64>,
    outcome: Option<Outcome>,
}

/// The newest version GitHub knows of, and its day. Said along with “nothing newer”: an old
/// `latest.json` put up again keeps everybody from hearing of a new version, and this is where it
/// can be seen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Latest {
    pub version: String,
    pub date: String,
}

/// What the last run's installation came to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    pub installed: bool,
    /// The version that was to be installed.
    pub to: String,
    pub why: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    /// This build updates itself.
    pub enabled: bool,
    pub test: bool,
    pub version: String,
    pub auto: bool,
    pub last_checked: Option<i64>,
    pub phase: Phase,
    pub got: u64,
    pub found: Option<Found>,
    /// Tell the user by itself: found, not skipped, not put off, and it runs on this system.
    pub offer: bool,
    pub latest: Option<Latest>,
    pub problem: Option<Said>,
    /// This copy can't be updated in place.
    pub blocked: Option<Said>,
    pub outcome: Option<Outcome>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Found {
    pub version: String,
    pub date: String,
    pub notes: Vec<Line>,
    pub size: u64,
    pub skipped: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Said {
    pub code: &'static str,
    pub text: String,
    /// The window may offer the download page.
    pub page: bool,
}

impl From<&Problem> for Said {
    fn from(p: &Problem) -> Self {
        Said { code: p.code(), text: p.text(), page: p.page_helps() }
    }
}

pub struct Updates {
    env: Env,
    store: Store,
    now: Mutex<Now>,
    /// One check at a time.
    checking: tokio::sync::Mutex<()>,
}

impl Updates {
    pub fn new(env: Env, store: Store) -> Self {
        let last = store.get().installing;
        if last.as_ref().is_some_and(|i| i.to == env.version && !i.done) {
            let _ = store.change(|p| p.installing.iter_mut().for_each(|i| i.done = true));
        }
        let outcome = last.and_then(|i| outcome_of(&i, &env.version, || env.installer.last_failure()));
        let now = Now {
            phase: Phase::Idle,
            found: None,
            put_off: None,
            latest: None,
            problem: None,
            blocked: None,
            got: 0,
            package: None,
            cancel: None,
            retry_at: None,
            outcome,
        };
        Self { env, store, now: Mutex::new(now), checking: tokio::sync::Mutex::new(()) }
    }

    fn lock(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn change<T>(&self, f: impl FnOnce(&mut Now) -> T) -> T {
        let out = f(&mut self.lock());
        (self.env.changed)();
        out
    }

    pub fn view(&self) -> View {
        let p = self.store.get();
        let now = self.lock();
        let skipped = |v: Version| p.skipped.as_deref().and_then(Version::parse) == Some(v);
        let found = now.found.as_ref().map(|r| Found {
            version: r.version.to_string(),
            date: r.date.clone(),
            notes: notes::lines(match crate::i18n::current() {
                crate::i18n::Lang::Zh => &r.notes_zh,
                crate::i18n::Lang::En => &r.notes_en,
            }),
            size: r.size,
            skipped: skipped(r.version),
        });
        let offer = now.found.as_ref().is_some_and(|r| !skipped(r.version) && now.put_off != Some(r.version) && self.system(r).is_none());
        View {
            enabled: self.env.enabled,
            test: super::config::TEST,
            version: self.env.version.clone(),
            auto: p.auto,
            last_checked: p.last_checked,
            phase: now.phase,
            got: now.got,
            found,
            offer,
            latest: now.latest.clone(),
            problem: now.problem.as_ref().map(Said::from),
            blocked: now.blocked.as_ref().map(Said::from),
            outcome: now.outcome.clone(),
        }
    }

    fn system(&self, r: &Release) -> Option<Problem> {
        (!verify::system_is_enough(r.system.as_deref(), &self.env.system)).then(|| Problem::System {
            version: r.version,
            needs: format!("{}{}", self.env.system_name, r.system.as_deref().unwrap_or_default()),
            has: format!("{}{}", self.env.system_name, self.env.system),
        })
    }

    fn net(&self, settings: &proxy::Settings, fail: fetch::Fail) -> Problem {
        Problem::Net { fail, unused_proxy: settings.https.is_none() && settings.other }
    }

    // ---- Looking ------------------------------------------------------------------------------

    /// Looks now. `asked`: somebody did, and hears what came of it; otherwise a failure is only
    /// remembered for the next try.
    pub async fn check(&self, asked: bool) {
        if !self.env.enabled {
            if asked {
                self.change(|n| n.problem = Some(Problem::NoUpdates));
            }
            return;
        }
        let _one = self.checking.lock().await;
        let go = self.change(|n| {
            if n.phase != Phase::Idle {
                return false; // Under way with one already.
            }
            n.phase = Phase::Checking;
            n.latest = None;
            n.problem = None;
            true
        });
        if !go {
            return;
        }
        let settings = (self.env.proxy)();
        let source = (self.env.source)();
        let answer = fetch::small(&source, &settings, LATEST, verify::MANIFEST_LIMIT).await;
        let now = (self.env.now)();
        // Answered by GitHub, whatever it said: that was today's.
        let answered = !answer.as_ref().is_err_and(|f| f.is_network());
        if answered {
            self.store.checked(now);
        }
        let read = match answer {
            Ok(bytes) => verify::read_manifest(&bytes, &source.key, self.env.target).map_err(Problem::from),
            Err(f) => Err(self.net(&settings, f)),
        };
        let latest = read.as_ref().ok().map(|r| Latest { version: r.version.to_string(), date: r.date.clone() });
        let newer = read.map(|r| Some(r).filter(|r| verify::is_newer(r.version, &self.env.version)));
        let blocked = match &newer {
            Ok(Some(r)) => self.system(r).or_else(|| self.env.installer.blocked(r)),
            _ => None,
        };
        self.change(|n| {
            n.phase = Phase::Idle;
            n.retry_at = (!answered).then_some(now + RETRY);
            match newer {
                Ok(found) => {
                    if found != n.found {
                        n.package = None;
                    }
                    n.latest = latest.filter(|_| asked && found.is_none());
                    n.found = found;
                    n.blocked = blocked;
                }
                Err(p) if asked => n.problem = Some(p),
                Err(_) => {}
            }
        });
    }

    /// Whether to look without being asked.
    fn due(&self) -> bool {
        let p = self.store.get();
        let now = (self.env.now)();
        // An hour from a clock that was set back since would last for ever.
        let wait = self.lock().retry_at.is_some_and(|t| now < t && t - now <= RETRY);
        self.env.enabled && p.auto && !wait && prefs::due(p.last_checked, now)
    }

    /// Looks by itself for as long as the app runs, once `visible` says the window is there.
    pub async fn run(self: Arc<Self>, visible: impl Fn() -> bool + Send + 'static) {
        if !self.env.enabled {
            return;
        }
        while !visible() {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        tokio::time::sleep(FIRST).await;
        loop {
            if self.due() {
                self.check(false).await;
            }
            tokio::time::sleep(LOOK).await;
        }
    }

    // ---- What the user decides ----------------------------------------------------------------

    pub fn set_auto(&self, on: bool) -> DbResult<()> {
        let r = self.store.change(|p| p.auto = on);
        (self.env.changed)();
        r
    }

    /// 这次先不装: not offered again before the next start.
    pub fn later(&self) {
        self.change(|n| {
            n.put_off = n.found.as_ref().map(|r| r.version);
            n.problem = None;
        });
    }

    /// The window was closed: what went wrong is said once.
    pub fn closed(&self) {
        self.change(|n| {
            n.problem = None;
            n.latest = None;
        });
    }

    /// 跳过这个版本: not offered again; a newer one is.
    pub fn skip(&self) -> DbResult<()> {
        let found = self.lock().found.as_ref().map(|r| r.version.to_string());
        let r = self.store.change(|p| p.skipped = found);
        self.change(|n| {
            if n.phase == Phase::Ready {
                n.phase = Phase::Idle;
                n.package = None;
            }
        });
        r
    }

    /// The window shows that the last installation went well: said once, not at every start. (What
    /// didn't go well stays until the user closes it.) The line stays for this run, and nobody is
    /// told of a change: the window has it already.
    pub fn shown(&self) {
        if self.lock().outcome.as_ref().is_some_and(|o| o.installed) {
            let _ = self.store.change(|p| p.installing = None);
        }
    }

    /// The user closed the line about the last installation.
    pub fn seen(&self) {
        let _ = self.store.change(|p| p.installing = None);
        self.change(|n| n.outcome = None);
    }

    // ---- Downloading ----------------------------------------------------------------------------

    /// Downloads the version found and checks it, into memory. Returns when done, failed or
    /// cancelled.
    pub async fn download(&self) {
        let cancel = Arc::new(tokio::sync::Notify::new());
        let Some(release) = self.change(|n| {
            let r = n.found.clone().filter(|_| n.phase == Phase::Idle)?;
            n.problem = None;
            n.blocked = self.system(&r).or_else(|| self.env.installer.blocked(&r));
            if n.blocked.is_some() {
                return None;
            }
            n.phase = Phase::Downloading;
            n.got = 0;
            n.cancel = Some(cancel.clone());
            Some(r)
        }) else {
            return;
        };
        // Whoever wants it doesn't skip it any more.
        let _ = self.store.change(|p| p.skipped = None);
        let got = tokio::select! {
            r = self.package(&release) => Some(r),
            _ = cancel.notified() => None,
        };
        self.change(|n| {
            n.cancel = None;
            n.phase = Phase::Idle;
            match got {
                Some(Ok(bytes)) => {
                    n.package = Some(Arc::new(bytes));
                    n.phase = Phase::Ready;
                }
                Some(Err(p)) => n.problem = Some(p),
                None => {}
            }
        });
    }

    async fn package(&self, release: &Release) -> Result<Vec<u8>, Problem> {
        let settings = (self.env.proxy)();
        let source = (self.env.source)();
        let signature = fetch::small(&source, &settings, &release.signature_path(), verify::SIGNATURE_LIMIT).await.map_err(|f| self.net(&settings, f))?;
        // As many bytes as the signed text says, not one more.
        let step = (release.size / 100).max(1);
        let progress = |got: u64| {
            let shown = {
                let mut n = self.lock();
                let go = got >= n.got + step || got == release.size;
                if go {
                    n.got = got;
                }
                go
            };
            if shown {
                (self.env.changed)();
            }
        };
        let bytes = fetch::get(&source, &settings, &release.path(), release.size as usize, &progress).await.map_err(|f| self.net(&settings, f))?;
        let (r, key) = (release.clone(), source.key.clone());
        crate::i18n::spawn_blocking(move || {
            let signature = String::from_utf8_lossy(&signature);
            verify::check_package(&bytes, &signature, &key, &r).map(|_| bytes)
        })
        .await
        .map_err(|e| Problem::Unpack { why: e.to_string() })?
        .map_err(Problem::from)
    }

    pub fn cancel(&self) {
        if let Some(c) = self.lock().cancel.take() {
            c.notify_one();
        }
    }

    // ---- Installing -----------------------------------------------------------------------------

    /// Unpacks the package and checks what is in it, before the user is asked anything. True: the
    /// questions can be asked, then [`Updates::install`].
    pub async fn prepare(self: &Arc<Self>) -> bool {
        let Some((release, package)) = self.change(|n| {
            let both = n.found.clone().zip(n.package.clone()).filter(|_| n.phase == Phase::Ready)?;
            n.phase = Phase::Preparing;
            n.problem = None;
            Some(both)
        }) else {
            return false;
        };
        let me = self.clone();
        let r = crate::i18n::spawn_blocking(move || match me.env.installer.blocked(&release) {
            Some(p) => Err(p),
            None => me.env.installer.prepare(&release, &package),
        })
        .await
        .unwrap_or_else(|e| Err(Problem::Unpack { why: e.to_string() }));
        self.change(|n| {
            let ok = r.is_ok();
            n.phase = if ok { Phase::Prepared } else { Phase::Ready };
            n.problem = r.err();
            ok
        })
    }

    /// The user stayed.
    pub async fn put_back(self: &Arc<Self>) {
        let was = self.change(|n| {
            let was = n.phase == Phase::Prepared;
            if was {
                n.phase = Phase::Ready;
            }
            was
        });
        if !was {
            return;
        }
        let me = self.clone();
        let _ = crate::i18n::spawn_blocking(move || me.env.installer.put_back()).await;
    }

    /// Puts the prepared version in place. True: this process has to end now, and the new version
    /// opens.
    pub async fn install(self: &Arc<Self>) -> bool {
        let Some(release) = self.change(|n| {
            let r = n.found.clone().filter(|_| n.phase == Phase::Prepared)?;
            n.phase = Phase::Installing;
            n.problem = None;
            Some(r)
        }) else {
            return false;
        };
        // Written first: a version that is in place and doesn't know why is better told than not.
        let _ = self.store.change(|p| {
            p.installing = Some(Installing { from: self.env.version.clone(), to: release.version.to_string(), at: (self.env.now)(), done: false, more: Default::default() });
        });
        let me = self.clone();
        let r = crate::i18n::spawn_blocking(move || {
            let r = me.env.installer.install(&release);
            // Not after `Stuck`: what was put aside is the only whole copy.
            if r.as_ref().is_err_and(|p| !matches!(p, Problem::Stuck { .. })) {
                me.env.installer.put_back();
            }
            r
        })
        .await
        .unwrap_or_else(|e| Err(Problem::Swap { why: e.to_string() }));
        let Err(problem) = r else { return true };
        let _ = self.store.change(|p| p.installing = None);
        self.change(|n| {
            n.phase = Phase::Ready;
            n.problem = Some(problem);
        });
        false
    }

    /// Removes what earlier updates left. Not on the way to the first window.
    pub fn clean(&self) {
        self.env.installer.clean();
    }
}

/// What `last` came to, by the version that runs now.
fn outcome_of(last: &Installing, current: &str, why: impl Fn() -> Option<String>) -> Option<Outcome> {
    if last.to == current {
        Some(Outcome { installed: true, to: last.to.clone(), why: None })
    } else if last.from == current && !last.done {
        Some(Outcome { installed: false, to: last.to.clone(), why: why().or_else(|| Some(trs!(UPDATE_NOT_FINISHED).into())) })
    } else {
        // Another was installed by hand since, or this one again after the new one had run.
        None
    }
}

#[cfg(test)]
impl Updates {
    pub fn is_due(&self) -> bool {
        self.due()
    }

    pub fn disable(&mut self) {
        self.env.enabled = false;
    }
}
