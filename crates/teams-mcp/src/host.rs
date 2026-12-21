//! The sign-in browser: started with its own profile, shown for the login, hidden afterwards.
//!
//! A cut-down take on rusty-teams' crates/app/src/linux_browser.rs (MIT, (c) Daniel Däschle):
//! one work account, no guest orgs, no parking of the idle tab.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use browser::{Browser, BrowserEvent, Config, Engine, LoginState, Mode, Watchdog, WatchdogConfig};

const CHROME_PROFILE: &str = "teams-mcp-chrome";
const FIREFOX_PROFILE: &str = "teams-mcp-firefox";
const HIDE_POLL: Duration = Duration::from_secs(2);
/// Consecutive polls the signed-in page must hold before the window hides.
const STABLE_POLLS: u32 = 2;

pub struct BrowserChoice {
    /// The browser to use instead of the detected one: a name as `installed` lists it, or a path.
    pub browser: Option<String>,
    /// The loopback port a Firefox-based browser is driven over; Chromium uses a private pipe.
    pub port: u16,
}

/// The sign-in browser's settings: a Chromium browser when one is installed (driven over a pipe,
/// no open port), otherwise what the machine has, always on a profile of its own.
pub fn config(choice: &BrowserChoice) -> Result<Config, browser::BrowserError> {
    let mut config = Config::detect()?;
    if let Some(wanted) = &choice.browser {
        config = config.with_executable(resolve(wanted)?);
    } else if config.engine == Engine::Firefox
        && let Some(chromium) = browser::installed_browsers()
            .into_iter()
            .find(|installed| installed.engine == Engine::Chromium)
    {
        config = config.with_executable(chromium.path);
    }
    let profile = match config.engine {
        Engine::Chromium => CHROME_PROFILE,
        Engine::Firefox => FIREFOX_PROFILE,
    };
    let mut config = config.with_profile_name(profile);
    if config.listens_on_port() && !config.debug_port_requested() {
        config = config.with_port(choice.port);
    }
    Ok(config)
}

/// Starts the browser and keeps it alive. The first run, and every later request for a login,
/// opens a visible window; once Teams is signed in the browser goes back to headless.
pub async fn start(config: Config) -> Result<Arc<dyn session::Transport>, browser::BrowserError> {
    let browser = Browser::new(config);
    let first_run = !Path::new(&browser.config().profile).exists();
    if first_run {
        eprintln!("teams-mcp: first run, opening a browser window to sign in to Teams");
        browser.login_window().await?;
    } else {
        browser.ensure_running().await?;
    }
    tokio::spawn(hide_after_login(browser.clone()));
    tokio::spawn(supervise(browser.clone()));
    let endpoint = format!("http://127.0.0.1:{}", browser.config().port);
    Ok(browser::session_transport(&browser, &endpoint))
}

async fn hide_after_login(browser: Browser) {
    let mut stable = 0;
    loop {
        tokio::time::sleep(HIDE_POLL).await;
        if browser.is_busy() || !browser.is_visible_managed() {
            stable = 0;
            continue;
        }
        let loaded = browser.status().await.is_ok_and(|status| {
            status.running
                && status.mode == Mode::Visible
                && status.login_state == LoginState::NotRequired
                && status
                    .tabs
                    .iter()
                    .any(|tab| tab.app == Some(browser::App::Teams) && !tab.parked)
        });
        if !(loaded && browser.teams_sign_in_ready().await) {
            stable = 0;
            continue;
        }
        stable += 1;
        if stable < STABLE_POLLS {
            continue;
        }
        stable = 0;
        match browser.headless().await {
            Ok(()) => eprintln!("teams-mcp: signed in, the browser now runs hidden"),
            Err(error) => eprintln!("teams-mcp: could not hide the browser: {error}"),
        }
    }
}

async fn supervise(browser: Browser) {
    let mut watchdog = Watchdog::spawn(browser.clone(), WatchdogConfig::default());
    while let Some(event) = watchdog.events.recv().await {
        match event {
            BrowserEvent::LoginRequired => {
                if browser.is_visible_managed() {
                    continue;
                }
                eprintln!("teams-mcp: Teams asks to sign in again, opening the browser window");
                if let Err(error) = browser.login_window().await {
                    eprintln!("teams-mcp: could not open the sign-in window: {error}");
                }
            }
            BrowserEvent::Hung => eprintln!("teams-mcp: the browser hung, restarting it"),
            BrowserEvent::Died => eprintln!("teams-mcp: the browser closed, restarting it"),
            BrowserEvent::Started | BrowserEvent::Restarted => {}
        }
    }
}

/// The browsers this machine has that can hold the Teams session: name, engine, executable.
pub fn installed() -> Vec<(String, &'static str, PathBuf)> {
    browser::installed_browsers()
        .into_iter()
        .map(|installed| {
            let engine = match installed.engine {
                Engine::Chromium => "chromium",
                Engine::Firefox => "firefox",
            };
            (installed.name, engine, installed.path)
        })
        .collect()
}

/// `wanted` as an executable: an existing path, else the one installed browser whose name
/// contains it, ignoring case ("chrome", "zen").
fn resolve(wanted: &str) -> Result<PathBuf, browser::BrowserError> {
    let path = PathBuf::from(wanted);
    if path.is_file() {
        return Ok(path);
    }
    let needle = wanted.to_lowercase();
    let matches: Vec<_> = installed()
        .into_iter()
        .filter(|(name, _, _)| name.to_lowercase().contains(&needle))
        .collect();
    match matches.as_slice() {
        [(_, _, path)] => Ok(path.clone()),
        [] => Err(browser::BrowserError::Environment(format!(
            "no installed browser matches \"{wanted}\" (see: teams-mcp browsers)"
        ))),
        many => Err(browser::BrowserError::Environment(format!(
            "\"{wanted}\" matches several browsers: {}",
            many.iter()
                .map(|(name, _, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}
