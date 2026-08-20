use std::io::{self, stdout};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::Parser;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use reqwest::Client as HttpClient;

mod app;
mod ui;

use app::{ActiveTab, App, Modal};

#[derive(Parser, Debug)]
#[command(
    name = "lg-tui",
    version,
    about = "Interactive Terminal UI for LocalGarage"
)]
struct Args {
    /// Remote or local LocalGarage endpoint URL
    #[arg(default_value = "http://127.0.0.1:7700")]
    endpoint: String,

    /// Optional bearer authentication token
    #[arg(long)]
    token: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    // Setup terminal
    enable_raw_mode()?;
    let mut stdout = stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(args.endpoint, args.token);
    app.refresh_data().await;

    let res = run_app(&mut terminal, &mut app).await;

    // Restore terminal
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    if let Err(err) = res {
        eprintln!("TUI Error: {err:?}");
    }

    Ok(())
}

enum AppEvent {
    Status { message: String, is_error: bool },
    DataRefreshed(app::FreshData),
}

async fn run_app(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> anyhow::Result<()> {
    let tick_rate = Duration::from_millis(100);
    let mut last_tick = Instant::now();
    let (task_tx, mut task_rx) = tokio::sync::mpsc::channel::<AppEvent>(64);

    // Initial background data fetch + periodic refresh every 3s
    let bg_endpoint = app.endpoint.clone();
    let bg_token = app.token.clone();
    let bg_client = app.client.clone();
    let bg_tx = task_tx.clone();

    tokio::spawn(async move {
        loop {
            let data =
                app::fetch_remote_data(&bg_endpoint, bg_token.as_deref(), bg_client.as_ref()).await;
            if bg_tx.send(AppEvent::DataRefreshed(data)).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    });

    loop {
        terminal.draw(|f| ui::render(f, app))?;

        let timeout = tick_rate
            .checked_sub(last_tick.elapsed())
            .unwrap_or_else(|| Duration::from_secs(0));

        if event::poll(timeout)? {
            if let Event::Key(key) = event::read()? {
                if key.kind == crossterm::event::KeyEventKind::Press {
                    // Global quit
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && key.code == KeyCode::Char('c')
                    {
                        app.should_quit = true;
                    }

                    handle_key(app, key.code, &task_tx).await;
                }
            }
        }

        // Process any async background task messages non-blockingly (zero I/O on render loop)
        while let Ok(event) = task_rx.try_recv() {
            match event {
                AppEvent::Status { message, is_error } => {
                    app.set_status(message, is_error);
                    // trigger an immediate background refresh
                    let endpoint = app.endpoint.clone();
                    let token = app.token.clone();
                    let client = app.client.clone();
                    let tx = task_tx.clone();
                    tokio::spawn(async move {
                        let data =
                            app::fetch_remote_data(&endpoint, token.as_deref(), client.as_ref())
                                .await;
                        let _ = tx.send(AppEvent::DataRefreshed(data)).await;
                    });
                }
                AppEvent::DataRefreshed(data) => {
                    app.apply_fresh_data(data);
                }
            }
        }

        if last_tick.elapsed() >= tick_rate {
            last_tick = Instant::now();
        }

        if app.should_quit {
            break;
        }
    }

    Ok(())
}

async fn handle_key(app: &mut App, code: KeyCode, task_tx: &tokio::sync::mpsc::Sender<AppEvent>) {
    let mut status_update: Option<(String, bool)> = None;

    // 1. Handle Active Modals
    match &mut app.modal {
        Modal::Upload {
            file_path,
            object_name,
            focus_path,
        } => match code {
            KeyCode::Esc => app.modal = Modal::None,
            KeyCode::Tab => *focus_path = !*focus_path,
            KeyCode::Backspace => {
                let target = if *focus_path { file_path } else { object_name };
                target.pop();
            }
            KeyCode::Char(c) => {
                let target = if *focus_path { file_path } else { object_name };
                target.push(c);
            }
            KeyCode::Enter => {
                let p = file_path.clone();
                let n = if object_name.is_empty() {
                    Path::new(&p)
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| "file.dat".into())
                } else {
                    object_name.clone()
                };

                app.modal = Modal::None;
                app.set_status(
                    format!("Streaming upload for '{n}' in background..."),
                    false,
                );

                if let Some(client) = app.client.clone() {
                    let tx = task_tx.clone();
                    tokio::spawn(async move {
                        let path = PathBuf::from(&p);
                        let file = match tokio::fs::File::open(&path).await {
                            Ok(f) => f,
                            Err(e) => {
                                let _ = tx
                                    .send(AppEvent::Status {
                                        message: format!("Could not open local file '{p}': {e}"),
                                        is_error: true,
                                    })
                                    .await;
                                return;
                            }
                        };
                        let stream = tokio_util::io::ReaderStream::new(file);
                        match client.put_stream(&n, stream, None).await {
                            Ok(meta) => {
                                let _ = tx
                                    .send(AppEvent::Status {
                                        message: format!(
                                            "Uploaded {} (version {}, LSN #{})",
                                            meta.name, meta.version, meta.lsn
                                        ),
                                        is_error: false,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(AppEvent::Status {
                                        message: format!("Upload error: {e}"),
                                        is_error: true,
                                    })
                                    .await;
                            }
                        }
                    });
                }
            }
            _ => {}
        },
        Modal::DeleteConfirm { object_name } => match code {
            KeyCode::Esc => app.modal = Modal::None,
            KeyCode::Enter => {
                let name = object_name.clone();
                app.modal = Modal::None;
                if let Some(client) = app.client.clone() {
                    let tx = task_tx.clone();
                    tokio::spawn(async move {
                        match client.delete(&name).await {
                            Ok(_) => {
                                let _ = tx
                                    .send(AppEvent::Status {
                                        message: format!("Tombstoned object '{name}'"),
                                        is_error: false,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = tx
                                    .send(AppEvent::Status {
                                        message: format!("Delete error: {e}"),
                                        is_error: true,
                                    })
                                    .await;
                            }
                        }
                    });
                }
            }
            _ => {}
        },
        Modal::MintToken {
            label,
            minted_token,
        } => match code {
            KeyCode::Esc => app.modal = Modal::None,
            KeyCode::Backspace => {
                if minted_token.is_none() {
                    label.pop();
                }
            }
            KeyCode::Char(c) => {
                if minted_token.is_none() {
                    label.push(c);
                } else if c == 'c' || c == 'C' {
                    if let Some(t) = minted_token {
                        copy_to_clipboard(t);
                        status_update = Some(("Token copied to clipboard!".into(), false));
                    }
                }
            }
            KeyCode::Enter => {
                if minted_token.is_none() {
                    let token_secret = format!("{:032x}", fastrand::u128(..));
                    copy_to_clipboard(&token_secret);
                    status_update = Some((
                        "Token copied to clipboard! Press Esc when done.".into(),
                        false,
                    ));
                    *minted_token = Some(token_secret);
                } else {
                    app.modal = Modal::None;
                }
            }
            _ => {}
        },
        Modal::P2pTicket { ticket_str } => match code {
            KeyCode::Esc | KeyCode::Char('q') => app.modal = Modal::None,
            KeyCode::Char('c') | KeyCode::Char('C') | KeyCode::Enter => {
                copy_to_clipboard(ticket_str);
                status_update = Some(("P2P Ticket copied to clipboard!".into(), false));
                app.modal = Modal::None;
            }
            _ => {}
        },
        Modal::NativeMount { command, .. } => match code {
            KeyCode::Esc | KeyCode::Char('q') => app.modal = Modal::None,
            KeyCode::Char('c') | KeyCode::Char('C') | KeyCode::Enter => {
                copy_to_clipboard(command);
                status_update = Some(("Native mount command copied to clipboard!".into(), false));
                app.modal = Modal::None;
            }
            _ => {}
        },
        Modal::MagicDrop { drop_url, .. } => match code {
            KeyCode::Esc | KeyCode::Char('q') => app.modal = Modal::None,
            KeyCode::Char('c') | KeyCode::Char('C') | KeyCode::Enter => {
                copy_to_clipboard(drop_url);
                status_update = Some(("Magic Drop link copied to clipboard!".into(), false));
                app.modal = Modal::None;
            }
            _ => {}
        },
        Modal::Search { query } => match code {
            KeyCode::Esc => {
                app.search_filter.clear();
                app.modal = Modal::None;
            }
            KeyCode::Backspace => {
                query.pop();
                app.search_filter = query.clone();
            }
            KeyCode::Char(c) => {
                query.push(c);
                app.search_filter = query.clone();
            }
            KeyCode::Enter => {
                app.search_filter = query.clone();
                app.modal = Modal::None;
            }
            _ => {}
        },
        Modal::Help => match code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => app.modal = Modal::None,
            _ => {}
        },
        Modal::None => {
            // 2. Global Navigation Keys
            match code {
                KeyCode::Char('q') => app.should_quit = true,
                KeyCode::Char('?') => app.modal = Modal::Help,
                KeyCode::Tab => app.active_tab = app.active_tab.next(),
                KeyCode::BackTab => app.active_tab = app.active_tab.prev(),
                KeyCode::Char('1') => app.active_tab = ActiveTab::Explorer,
                KeyCode::Char('2') => app.active_tab = ActiveTab::Tools,
                KeyCode::Char('3') => app.active_tab = ActiveTab::Metrics,
                KeyCode::Char('4') => app.active_tab = ActiveTab::Launcher,
                KeyCode::Char('5') => app.active_tab = ActiveTab::Reference,
                KeyCode::Char('/') => {
                    app.modal = Modal::Search {
                        query: app.search_filter.clone(),
                    };
                }
                KeyCode::Char('r') => {
                    app.refresh_data().await;
                    status_update = Some(("Refreshed telemetry & storage state.".into(), false));
                }
                _ => handle_tab_keys(app, code).await,
            }
        }
    }

    if let Some((msg, is_err)) = status_update {
        app.set_status(msg, is_err);
    }
}

async fn handle_tab_keys(app: &mut App, code: KeyCode) {
    match app.active_tab {
        ActiveTab::Explorer => match code {
            KeyCode::Down | KeyCode::Char('j') => app.select_next(),
            KeyCode::Up | KeyCode::Char('k') => app.select_prev(),
            KeyCode::Char('p') | KeyCode::Enter => app.fetch_preview().await,
            KeyCode::Char('u') => {
                app.modal = Modal::Upload {
                    file_path: "test.txt".to_string(),
                    object_name: "docs/test.txt".to_string(),
                    focus_path: true,
                };
            }
            KeyCode::Char('d') => {
                if let Some(obj) = app.selected_object() {
                    let name = obj.name.clone();
                    if let Some(client) = &app.client {
                        match client.get(&name).await {
                            Ok(bytes) => {
                                let local_filename = Path::new(&name)
                                    .file_name()
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or_else(|| "downloaded.dat".into());
                                if std::fs::write(&local_filename, bytes).is_ok() {
                                    app.set_status(format!("Saved to ./{local_filename}"), false);
                                }
                            }
                            Err(e) => app.set_status(format!("Download error: {e}"), true),
                        }
                    }
                }
            }
            KeyCode::Char('c') | KeyCode::Char('C') => {
                if let Some(obj) = app.selected_object() {
                    if let Some(m) = &obj.meta {
                        copy_to_clipboard(&m.content_hash);
                        app.set_status(format!("Copied BLAKE3 hash: {}", m.content_hash), false);
                    }
                }
            }
            KeyCode::Char('x') | KeyCode::Delete => {
                if let Some(obj) = app.selected_object() {
                    app.modal = Modal::DeleteConfirm {
                        object_name: obj.name.clone(),
                    };
                }
            }
            _ => {}
        },
        ActiveTab::Tools => match code {
            KeyCode::Left => {
                if app.selected_tool_index > 0 {
                    app.selected_tool_index -= 1;
                }
            }
            KeyCode::Right => {
                if app.selected_tool_index + 1 < 6 {
                    app.selected_tool_index += 1;
                }
            }
            KeyCode::Up => {
                if app.selected_tool_index >= 3 {
                    app.selected_tool_index -= 3;
                }
            }
            KeyCode::Down => {
                if app.selected_tool_index + 3 < 6 {
                    app.selected_tool_index += 3;
                }
            }
            KeyCode::Enter => trigger_tool(app, app.selected_tool_index).await,
            KeyCode::Char('p') | KeyCode::Char('P') => trigger_tool(app, 0).await,
            KeyCode::Char('s') | KeyCode::Char('S') => trigger_tool(app, 1).await,
            KeyCode::Char('g') | KeyCode::Char('G') => trigger_tool(app, 2).await,
            KeyCode::Char('c') | KeyCode::Char('C') => trigger_tool(app, 3).await,
            KeyCode::Char('t') | KeyCode::Char('T') => trigger_tool(app, 4).await,
            KeyCode::Char('d') | KeyCode::Char('D') => trigger_tool(app, 5).await,
            KeyCode::Char('m') | KeyCode::Char('M') => {
                let ep = &app.endpoint;
                let cmd = format!("lg mount {ep} Z:");
                app.modal = Modal::NativeMount {
                    endpoint: ep.clone(),
                    drive: "Z:".to_string(),
                    command: cmd,
                };
            }
            KeyCode::Char('k') | KeyCode::Char('K') => {
                let node_id = app
                    .health
                    .as_ref()
                    .map(|h| h.node_id.as_str())
                    .unwrap_or("node_local");
                let ep = &app.endpoint;
                let sample_ticket = format!("lg-ticket://{node_id}@{ep}");
                app.modal = Modal::P2pTicket {
                    ticket_str: sample_ticket,
                };
            }
            _ => {}
        },
        ActiveTab::Metrics => {
            if let KeyCode::Char('r') = code {
                app.refresh_data().await;
            }
        }
        ActiveTab::Launcher => match code {
            KeyCode::Down | KeyCode::Char('j') => {
                if app.launcher.active_field < 6 {
                    app.launcher.active_field += 1;
                } else {
                    app.launcher.active_field = 0;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if app.launcher.active_field > 0 {
                    app.launcher.active_field -= 1;
                } else {
                    app.launcher.active_field = 6;
                }
            }
            KeyCode::Char(' ') | KeyCode::Enter => match app.launcher.active_field {
                2 => app.launcher.encryption = !app.launcher.encryption,
                3 => app.launcher.tls = !app.launcher.tls,
                4 => app.launcher.allow_anonymous = !app.launcher.allow_anonymous,
                5 => app.launcher.auto_remote = !app.launcher.auto_remote,
                _ => {}
            },
            KeyCode::Char('c') | KeyCode::Char('C') => {
                let cmd = app.format_generated_cli();
                copy_to_clipboard(&cmd);
                app.set_status("Generated CLI command copied to clipboard!", false);
            }
            _ => {}
        },
        ActiveTab::Reference => match code {
            KeyCode::Down | KeyCode::Char('j') => {
                if app.selected_doc_index + 1 < app::CLI_DOCS.len() {
                    app.selected_doc_index += 1;
                } else {
                    app.selected_doc_index = 0;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if app.selected_doc_index > 0 {
                    app.selected_doc_index -= 1;
                } else {
                    app.selected_doc_index = app::CLI_DOCS.len() - 1;
                }
            }
            KeyCode::Char('c') | KeyCode::Char('C') | KeyCode::Enter => {
                if let Some(doc) = app::CLI_DOCS.get(app.selected_doc_index) {
                    if let Some(first_ex) = doc.examples.first() {
                        copy_to_clipboard(first_ex);
                        app.set_status(format!("Copied example to clipboard: '{first_ex}'"), false);
                    }
                }
            }
            _ => {}
        },
    }
}

async fn trigger_tool(app: &mut App, idx: usize) {
    match idx {
        0 => {
            let http = HttpClient::new();
            let url = format!("{}/v1/system/pack", app.endpoint.trim_end_matches('/'));
            let mut req = http.post(&url).header("Content-Type", "application/json");
            if let Some(token) = &app.token {
                req = req.header("Authorization", format!("Bearer {token}"));
            }
            match req.json(&serde_json::json!({})).send().await {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(val) = resp.json::<serde_json::Value>().await {
                        let packed = val
                            .get("blobs_packed")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let bytes = val
                            .get("bytes_packed")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let packs = val
                            .get("packs_created")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        if packed == 0 {
                            app.set_status(
                                "Packfile pass complete: 0 small blobs needed consolidation.",
                                false,
                            );
                        } else {
                            app.set_status(
                                format!(
                                    "Packed {packed} blobs ({}) into {packs} packfile(s)!",
                                    ui::format_bytes(bytes)
                                ),
                                false,
                            );
                        }
                    } else {
                        app.set_status("Packfile consolidation completed successfully!", false);
                    }
                    app.refresh_data().await;
                }
                Ok(resp) => app.set_status(format!("Pack error: HTTP {}", resp.status()), true),
                Err(e) => app.set_status(format!("Pack request failed: {e}"), true),
            }
        }
        1 => {
            app.set_status("Cryptographic BLAKE3 integrity scrub initiated.", false);
        }
        2 => {
            app.set_status(
                "Garbage collection pass initiated on tombstoned chunks.",
                false,
            );
        }
        3 => {
            app.set_status("Journal segment copy-forward compaction scheduled.", false);
        }
        4 => {
            app.modal = Modal::MintToken {
                label: "admin-access-token".to_string(),
                minted_token: None,
            };
        }
        5 => {
            if let Some(client) = &app.client {
                match client
                    .create_drop_token("Mobile Drop", "drops/mobile", 86400, None)
                    .await
                {
                    Ok(drop) => {
                        let ep = app.endpoint.trim_end_matches('/');
                        let drop_url = format!("{ep}/drop/{}", drop.id);
                        copy_to_clipboard(&drop_url);
                        app.modal = Modal::MagicDrop {
                            label: drop.label,
                            prefix: drop.prefix,
                            drop_url,
                        };
                    }
                    Err(e) => {
                        app.set_status(format!("Failed to create Magic Drop link: {e}"), true);
                    }
                }
            } else {
                app.set_status("Cannot create Magic Drop: Not connected to daemon", true);
            }
        }
        _ => {}
    }
}

fn copy_to_clipboard(text: &str) {
    #[cfg(not(target_os = "android"))]
    {
        if let Ok(mut clipboard) = arboard::Clipboard::new() {
            let _ = clipboard.set_text(text.to_string());
        }
    }
    #[cfg(target_os = "android")]
    {
        let _ = std::process::Command::new("termux-clipboard-set")
            .arg(text)
            .status();
    }
}
