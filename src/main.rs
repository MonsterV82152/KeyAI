//! KeyAI binary: logger setup, config loading, and CLI dispatch.
//!
//! With no action flags the popup GUI starts (first instance) or a command is
//! forwarded to the running instance (second instance): `--toggle`, `--show`,
//! `--quit`, default "toggle". `--purge`, `--ask`, and `--set-key` stay
//! headless. `--install-hotkey` / `--remove-hotkey` manage a GNOME custom
//! shortcut via gsettings. Nothing here panics on fallible paths.

use std::fs::{File, OpenOptions};
use std::io::{IsTerminal, Write};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use clap::Parser;
use eframe::egui;
use keyai::agent::{Agent, AgentEvent};
use keyai::cli::Cli;
use keyai::config::Config;
use keyai::error::{KeyAiError, Result};
use keyai::provider::build_provider;
use keyai::secret::{resolve_api_key, KeyringStore};
use keyai::storage::Storage;
use keyai::{paths, storage};
use log::{LevelFilter, Log, Metadata, Record};

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logger(cli.verbose);
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("keyai: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> Result<()> {
    // Key storage needs no config; handle it before loading one so it works
    // on a fresh machine (or with a broken config file).
    if let Some(account) = &cli.set_key {
        return set_key(account);
    }

    paths::ensure_dirs()?;
    let config_path = match &cli.config {
        Some(path) => path.clone(),
        None => paths::config_file()?,
    };
    let config = Config::load(&config_path)?;
    config.validate()?;
    log::debug!("loaded config from {}", config_path.display());

    if cli.purge {
        return purge_sessions(&config);
    }

    if let Some(prompt) = &cli.ask {
        return ask(
            &config,
            cli.provider.as_deref(),
            prompt,
            cli.continue_session,
        );
    }

    if let Some(binding) = &cli.install_hotkey {
        return keyai::hotkey::install(binding);
    }
    if cli.remove_hotkey {
        return keyai::hotkey::remove();
    }

    run_gui(cli, config, config_path)
}

/// GUI path: single-instance guard, then either forward a command to the
/// running popup or start it. Unix-only (the instance socket is Unix).
#[cfg(unix)]
fn run_gui(cli: &Cli, config: Config, config_path: std::path::PathBuf) -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use keyai::app::presets;
    use keyai::app::state::{startup_choice_for, Startup};
    use keyai::app::worker::WorkerSpec;
    use keyai::app::KeyAiApp;
    use keyai::instance::Instance;

    let socket = paths::socket_path()?;
    let provider_id = cli
        .provider
        .clone()
        .unwrap_or_else(|| config.active_provider.clone());

    match Instance::acquire(&socket)? {
        Instance::Second(mut second) => {
            // Map flags to a one-line command; no-arg defaults to toggle.
            let cmd = if cli.quit {
                "quit"
            } else if cli.show {
                "show"
            } else {
                "toggle"
            };
            second.send_command(cmd)?;
            log::info!("sent {cmd:?} to the running instance");
            Ok(())
        }
        Instance::First(first) => {
            if cli.quit {
                log::info!("no running instance; nothing to quit");
                return Ok(());
            }
            let profile = config
                .providers
                .get(&provider_id)
                .ok_or_else(|| {
                    KeyAiError::Config(format!(
                        "provider '{provider_id}' is not present in [providers]"
                    ))
                })?
                .clone();
            // A keyring failure (no secret service, locked collection) must
            // not prevent startup: onboarding can still configure a provider.
            let api_key = match resolve_api_key(&provider_id, &profile, &KeyringStore::new(), true)
            {
                Ok(key) => key,
                Err(e) => {
                    log::warn!("could not resolve the API key ({e}); continuing without one");
                    None
                }
            };
            let needs_key = presets::needs_key(&profile.preset);
            let spec = match startup_choice_for(
                config.providers.is_empty(),
                needs_key,
                api_key.as_deref(),
            ) {
                Startup::FreshSession => Some(WorkerSpec {
                    db_path: if config.app.session_retention_days == 0 {
                        None
                    } else {
                        Some(paths::db_file()?)
                    },
                    config: config.clone(),
                    provider_id: provider_id.clone(),
                    profile,
                    api_key,
                }),
                Startup::Onboarding => {
                    log::warn!("no usable provider/key; showing onboarding");
                    None
                }
            };

            // winit 0.30 ignores Visible(false/true) on native Wayland, so
            // hide/show requires X11/XWayland: strip the Wayland env before
            // eframe picks a backend. WINIT_UNIX_BACKEND does nothing in 0.30.
            if config.app.backend == "x11" {
                std::env::remove_var("WAYLAND_DISPLAY");
                std::env::remove_var("WAYLAND_SOCKET");
                log::info!("backend=x11: removed WAYLAND_DISPLAY/WAYLAND_SOCKET");
            }

            let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
            let stop = Arc::new(AtomicBool::new(false));
            let forwarder: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> =
                Arc::new(Mutex::new(None));

            let level = keyai::app::window_level(config.app.always_on_top);
            log::info!(
                "window level at creation: {level:?} (always_on_top={})",
                config.app.always_on_top
            );
            let viewport = egui::ViewportBuilder::default()
                .with_decorations(config.app.native_decorations)
                .with_transparent(true)
                .with_inner_size([config.app.window_width, config.app.window_height])
                .with_resizable(false)
                .with_window_level(level)
                .with_title("KeyAI")
                .with_app_id("dev.keyai.KeyAI");
            let options = eframe::NativeOptions {
                viewport,
                renderer: eframe::Renderer::Glow,
                centered: true,
                ..Default::default()
            };

            let stop_fwd = Arc::clone(&stop);
            let slot_fwd = Arc::clone(&forwarder);
            let result = eframe::run_native(
                "KeyAI",
                options,
                Box::new(move |cc| {
                    // Forward instance commands into the app's channel and
                    // wake the UI (logic() runs even while hidden).
                    let ctx = cc.egui_ctx.clone();
                    let handle = std::thread::Builder::new()
                        .name("keyai-commands".to_string())
                        .spawn(move || {
                            while !stop_fwd.load(Ordering::Relaxed) {
                                match first.commands().recv_timeout(Duration::from_millis(100)) {
                                    Ok(cmd) => {
                                        if cmd_tx.send(cmd).is_err() {
                                            break;
                                        }
                                        ctx.request_repaint();
                                    }
                                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                }
                            }
                            // Dropping `first` here removes the socket and
                            // joins the accept thread.
                        })
                        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
                    *slot_fwd.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
                    Ok(Box::new(
                        KeyAiApp::new(cc, config, provider_id, spec, cmd_rx)
                            .with_config_path(config_path),
                    ))
                }),
            );

            stop.store(true, Ordering::Relaxed);
            if let Some(handle) = forwarder.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = handle.join();
            }
            if let Err(e) = &result {
                log::error!("eframe exited with an error: {e}");
            }
            result.map_err(|e| KeyAiError::Other(format!("GUI failed: {e}")))
        }
    }
}

#[cfg(not(unix))]
fn run_gui(_cli: &Cli, _config: Config, _config_path: std::path::PathBuf) -> Result<()> {
    Err(KeyAiError::Other(
        "the popup GUI requires a Unix platform (single-instance socket)".to_string(),
    ))
}

fn purge_sessions(config: &Config) -> Result<()> {
    let days = config.app.session_retention_days;
    if days == 0 {
        println!("Retention is 0 days (in-memory only); nothing to purge.");
        return Ok(());
    }
    let db_path = paths::db_file()?;
    let store = Storage::open(&db_path)?;
    let purged = store.purge_expired(storage::now_ts(), days)?;
    println!("Purged {purged} expired session(s) (retention: {days} days).");
    Ok(())
}

/// Headless key storage: read a secret from STDIN and write it to the OS
/// keyring. The secret is never echoed; failures exit non-zero via main().
fn set_key(account_arg: &str) -> Result<()> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    keyai::cli::store_key_from_reader(&KeyringStore::new(), account_arg, &mut input)?;
    println!("stored key for {} in keyring", account_arg.trim());
    Ok(())
}

/// Headless one-shot agent turn: streams assistant text to stdout, tool
/// status to stderr, and exits non-zero with a concise message on failure.
///
/// `--continue` (or a `/compact [focus]` prompt) reuses the most recent
/// session instead of creating a fresh one; `/compact` runs compaction and
/// prints its note instead of asking the model.
///
/// Retry duplication guard: on a TTY, deltas stream live and a retry rolls
/// the cursor back to the attempt start (DECSC/DECRC) and erases the partial
/// text. When stdout is piped, deltas are buffered per attempt and committed
/// on success, so a discarded attempt never leaks into the output.
fn ask(
    config: &Config,
    provider_id: Option<&str>,
    prompt: &str,
    continue_session: bool,
) -> Result<()> {
    let id = provider_id.unwrap_or(&config.active_provider);
    let profile = config.providers.get(id).ok_or_else(|| {
        KeyAiError::Config(format!("provider '{id}' is not present in [providers]"))
    })?;
    let keyring = KeyringStore::new();
    let api_key = resolve_api_key(id, profile, &keyring, true)?;
    let provider = build_provider(profile, api_key.as_deref())?;
    let storage = if config.app.session_retention_days == 0 {
        Storage::open_in_memory()?
    } else {
        Storage::open(&paths::db_file()?)?
    };
    let compact_focus = keyai::agent::parse_compact(prompt);
    let session_id = if continue_session || compact_focus.is_some() {
        match storage.list_sessions(1)?.first() {
            Some(row) => row.id,
            None => storage.create_session(id, &profile.model)?,
        }
    } else {
        storage.create_session(id, &profile.model)?
    };
    let agent = Agent::new(provider, config.clone(), storage, Arc::new(keyring))?;

    // Manual compaction: no model turn, just the summary + note.
    if let Some(focus) = compact_focus {
        let info = agent.compact(
            session_id,
            (!focus.is_empty()).then_some(focus.as_str()),
            &mut |event| {
                if let AgentEvent::Note(text) = event {
                    eprintln!("{text}");
                }
            },
        )?;
        println!("{}", info.note());
        return Ok(());
    }

    let mut stdout = std::io::stdout();
    let tty = stdout.is_terminal();
    // Text produced by the current attempt that is not yet committed.
    let mut pending = String::new();
    if tty {
        let _ = write!(stdout, "\x1b7"); // save cursor: retry rollback point
    }
    let result = agent.run_turn(session_id, prompt, &mut |event| match event {
        AgentEvent::AssistantDelta(text) => {
            pending.push_str(&text);
            if tty {
                let _ = write!(stdout, "{text}");
                let _ = stdout.flush();
            }
        }
        AgentEvent::ToolStarted { name, summary, .. } => {
            commit_attempt(&mut stdout, &mut pending, tty);
            if tty {
                let _ = write!(stdout, "\x1b7"); // next attempt's rollback point
            }
            eprintln!("[tool] {name}: {summary}");
        }
        AgentEvent::ToolFinished {
            name, summary, ok, ..
        } => {
            let status = if ok { "ok" } else { "FAILED" };
            eprintln!("[tool] {name} {status}: {summary}");
        }
        AgentEvent::Retry { attempt, reason } => {
            if tty {
                // Restore the attempt-start cursor and erase partial output.
                let _ = write!(stdout, "\x1b8\x1b[0J\x1b7");
                let _ = stdout.flush();
            }
            pending.clear();
            eprintln!("[retry] attempt {attempt} failed ({reason}); retrying…");
        }
        // Done needs no extra output; errors are reported by main().
        AgentEvent::Done { .. } | AgentEvent::Error(_) => {}
        AgentEvent::Compacted {
            messages_summarized,
            freed_tokens_estimate,
            ..
        } => {
            eprintln!(
                "[compact] summarized {messages_summarized} earlier messages \
                 (~{freed_tokens_estimate} tokens freed)"
            );
        }
        AgentEvent::Note(text) => eprintln!("{text}"),
    });
    // Commit whatever the final attempt produced (also on failure, mirroring
    // the old live output), then terminate the streamed line.
    commit_attempt(&mut stdout, &mut pending, tty);
    println!();
    result.map(|_| ())
}

/// Commit the current attempt's buffered text: on a TTY it was already
/// streamed live, so just drop the buffer; otherwise write it now.
fn commit_attempt(stdout: &mut impl Write, pending: &mut String, tty: bool) {
    if !pending.is_empty() {
        if !tty {
            let _ = write!(stdout, "{pending}");
        }
        pending.clear();
    }
}

/// Minimal logger: everything at or below the chosen level goes to stderr,
/// and additionally to the XDG state log file when it can be opened.
struct SimpleLogger {
    level: LevelFilter,
    file: Option<Mutex<File>>,
}

impl Log for SimpleLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= self.level
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!(
            "{} [{}] {}: {}",
            chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ"),
            record.level(),
            record.target(),
            record.args()
        );
        eprintln!("{line}");
        if let Some(file) = &self.file {
            if let Ok(mut file) = file.lock() {
                let _ = writeln!(file, "{line}");
            }
        }
    }

    fn flush(&self) {
        if let Some(file) = &self.file {
            if let Ok(mut file) = file.lock() {
                let _ = file.flush();
            }
        }
    }
}

fn open_log_file() -> Option<File> {
    let path = paths::log_file().ok()?;
    paths::ensure_dirs().ok()?;
    OpenOptions::new().create(true).append(true).open(path).ok()
}

fn init_logger(verbose: bool) {
    let level = if verbose {
        LevelFilter::Debug
    } else {
        LevelFilter::Info
    };
    let logger = SimpleLogger {
        level,
        file: open_log_file().map(Mutex::new),
    };
    // Fails only if a logger is already installed; harmless here.
    let _ = log::set_boxed_logger(Box::new(logger));
    log::set_max_level(level);
    log::debug!("logger initialized at {level}");
}
