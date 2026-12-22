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
use std::fs;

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

    /// Accept invalid HTTPS certificates. Use only for explicitly trusted development endpoints.
    #[arg(long)]
    insecure: bool,

    /// PEM CA certificate to trust in addition to the platform roots.
    #[arg(long, value_name = "PATH")]
    ca_cert: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let http = build_http_client(&args)?;
    let mut app = App::new(args.endpoint, args.token, http)?;

    let mut terminal_guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(stdout());
    let mut terminal = Terminal::new(backend)?;

    let res = run_app(&mut terminal, &mut app).await;

    terminal_guard.restore(&mut terminal)?;

    res
}

fn build_http_client(args: &Args) -> anyhow::Result<HttpClient> {
    let mut builder = HttpClient::builder()
        .connect_timeout(Duration::from_secs(3))
        .read_timeout(Duration::from_secs(30))
        .tcp_nodelay(true)
        .user_agent(concat!("localgarage-tui/", env!("CARGO_PKG_VERSION")));
    if args.insecure {
        builder = builder.danger_accept_invalid_certs(true);
    }
    if let Some(path) = &args.ca_cert {
        let pem = fs::read(path)?;
        builder = builder.add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
    }
    Ok(builder.build()?)
}

struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    fn enter() -> anyhow::Result<Self> {
        enable_raw_mode()?;
        let mut output = stdout();
        if let Err(error) = execute!(output, EnterAlternateScreen, EnableMouseCapture) {
            let _ = disable_raw_mode();
            return Err(error.into());
        }
        Ok(Self { active: true })
    }

    fn restore(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    ) -> anyhow::Result<()> {
        if self.active {
            disable_raw_mode()?;
            execute!(
                terminal.backend_mut(),
                LeaveAlternateScreen,
                DisableMouseCapture
            )?;
            terminal.show_cursor()?;
            self.active = false;
        }
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = disable_raw_mode();
            let _ = execute!(stdout(), LeaveAlternateScreen, DisableMouseCapture);
        }
    }
}

enum AppEvent {
    Status {
        message: String,
        is_error: bool,
    },
    /// A GC preview succeeded; a second [G] within the window collects.
    GcPreviewed,
    RefreshRequested,
    DataRefreshed(Box<app::FreshData>),
    SystemStats(app::SystemStats),
    PreviewFetched(Option<String>),
    OpenModal(Modal),
}

async fn run_app(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> anyhow::Result<()> {
    let poll_interval = Duration::from_millis(100);
    let (task_tx, mut task_rx) = tokio::sync::mpsc::channel::<AppEvent>(64);
    let mut dirty = true;

    // Scheduling is separate from the fetch itself. This guarantees that a
    // slow node cannot create overlapping refreshes or unbounded tasks.
    let refresh_tx = task_tx.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(3));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if refresh_tx.send(AppEvent::RefreshRequested).await.is_err() {
                break;
            }
        }
    });

    let stats_tx = task_tx.clone();
    tokio::spawn(async move {
        let collector = std::sync::Arc::new(std::sync::Mutex::new(app::SystemCollector::new()));
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let collector = collector.clone();
            let stats = match tokio::task::spawn_blocking(move || {
                let mut guard = collector
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.collect()
            })
            .await
            {
                Ok(stats) => stats,
                Err(_) => continue,
            };
            if stats_tx.send(AppEvent::SystemStats(stats)).await.is_err() {
                break;
            }
        }
    });

    request_refresh(app, &task_tx, true);

    loop {
        if dirty {
            terminal.draw(|f| ui::render(f, app))?;
            dirty = false;
        }

        if event::poll(poll_interval)? {
            match event::read()? {
                Event::Key(key) if key.kind == crossterm::event::KeyEventKind::Press => {
                    // Global quit
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && key.code == KeyCode::Char('c')
                    {
                        app.should_quit = true;
                        continue;
                    }

                    handle_key(app, key.code, &task_tx);
                    dirty = true;
                }
                Event::Resize(_, _) => {
                    dirty = true;
                }
                _ => {}
            }
        }

        // Process any async background task messages non-blockingly (zero I/O on render loop)
        while let Ok(event) = task_rx.try_recv() {
            match event {
                AppEvent::Status { message, is_error } => {
                    app.operation_in_flight = false;
                    app.set_status(message, is_error);
                    request_refresh(app, &task_tx, true);
                    dirty = true;
                }
                AppEvent::GcPreviewed => {
                    app.gc_confirm_until = Some(Instant::now() + app::GC_CONFIRM_WINDOW);
                }
                AppEvent::RefreshRequested => {
                    request_refresh(app, &task_tx, false);
                }
                AppEvent::DataRefreshed(data) => {
                    app.apply_fresh_data(*data);
                    dirty = true;
                }
                AppEvent::SystemStats(stats) => {
                    app.sys_stats = stats;
                    dirty = true;
                }
                AppEvent::PreviewFetched(preview) => {
                    app.preview_content = preview;
                    dirty = true;
                }
                AppEvent::OpenModal(modal) => {
                    app.modal = modal;
                    dirty = true;
                }
            }
        }

        if app.should_quit {
            break;
        }
    }

    Ok(())
}

fn request_refresh(app: &mut App, task_tx: &tokio::sync::mpsc::Sender<AppEvent>, force_list: bool) {
    if app.refresh_in_flight {
        return;
    }
    app.refresh_in_flight = true;
    app.is_loading = true;
    let endpoint = app.endpoint.clone();
    let token = app.token.clone();
    let client = app.client.clone();
    let http = app.http.clone();
    let last_objects_lsn = if force_list {
        None
    } else {
        app.last_objects_lsn
    };
    let tx = task_tx.clone();
    tokio::spawn(async move {
        let data = app::fetch_remote_data(
            &endpoint,
            token.as_deref(),
            client.as_ref(),
            &http,
            last_objects_lsn,
        )
        .await;
        let _ = tx.send(AppEvent::DataRefreshed(Box::new(data))).await;
    });
}

fn handle_key(app: &mut App, code: KeyCode, task_tx: &tokio::sync::mpsc::Sender<AppEvent>) {
    let mut status_update: Option<(String, bool)> = None;
    let mut rebuild_search = false;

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
                        // Declare the length so bounded-quota accounts accept
                        // the upload; the SDK fails the request if the file
                        // changes size underneath it.
                        let len = match file.metadata().await {
                            Ok(metadata) => metadata.len(),
                            Err(e) => {
                                let _ = tx
                                    .send(AppEvent::Status {
                                        message: format!("Could not stat local file '{p}': {e}"),
                                        is_error: true,
                                    })
                                    .await;
                                return;
                            }
                        };
                        let stream = tokio_util::io::ReaderStream::with_capacity(
                            tokio::io::AsyncReadExt::take(file, len),
                            UPLOAD_READ_CHUNK,
                        );
                        match client.put_stream_sized(&n, stream, len, None).await {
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
                    let command = format!(
                        "lg token mint <DATA_DIR> \"{}\"",
                        label.trim().replace('"', "'")
                    );
                    copy_to_clipboard(&command);
                    status_update = Some((
                        "Real token command copied; run it on the daemon host.".into(),
                        false,
                    ));
                    *minted_token = Some(command);
                } else {
                    app.modal = Modal::None;
                }
            }
            _ => {}
        },
        Modal::Guide {
            body, copy_text, ..
        } => match code {
            KeyCode::Esc | KeyCode::Char('q') => app.modal = Modal::None,
            KeyCode::Char('c') | KeyCode::Char('C') | KeyCode::Enter => {
                if let Some(text) = copy_text {
                    copy_to_clipboard(text);
                    status_update = Some(("Command copied to clipboard.".into(), false));
                } else {
                    status_update = Some((body.clone(), false));
                }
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
                rebuild_search = true;
                app.modal = Modal::None;
            }
            KeyCode::Backspace => {
                query.pop();
                app.search_filter = query.clone();
                rebuild_search = true;
            }
            KeyCode::Char(c) => {
                query.push(c);
                app.search_filter = query.clone();
                rebuild_search = true;
            }
            KeyCode::Enter => {
                app.search_filter = query.clone();
                rebuild_search = true;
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
                    request_refresh(app, task_tx, true);
                    app.set_status("Refresh requested; existing requests are coalesced.", false);
                }
                _ => handle_tab_keys(app, code, task_tx),
            }
        }
    }

    if rebuild_search {
        app.rebuild_visible_indices();
    }
    if let Some((msg, is_err)) = status_update {
        app.set_status(msg, is_err);
    }
}

fn handle_tab_keys(app: &mut App, code: KeyCode, task_tx: &tokio::sync::mpsc::Sender<AppEvent>) {
    match app.active_tab {
        ActiveTab::Explorer => match code {
            KeyCode::Down | KeyCode::Char('j') => app.select_next(),
            KeyCode::Up | KeyCode::Char('k') => app.select_prev(),
            KeyCode::Char('p') | KeyCode::Enter => {
                if let Some(obj) = app.selected_object() {
                    let name = obj.name.clone();
                    let client = app.client.clone();
                    let tx = task_tx.clone();
                    tokio::spawn(async move {
                        if let Some(client) = client {
                            let preview = match client.get_range(&name, 0, Some(4096)).await {
                                Ok(bytes) => Some(String::from_utf8_lossy(&bytes).to_string()),
                                Err(_) => None,
                            };
                            let _ = tx.send(AppEvent::PreviewFetched(preview)).await;
                        }
                    });
                }
            }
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
                    let client = app.client.clone();
                    let tx = task_tx.clone();
                    tokio::spawn(async move {
                        let Some(client) = client else {
                            return;
                        };
                        let local_filename = Path::new(&name)
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_else(|| "downloaded.dat".into());

                        let _ = tx
                            .send(AppEvent::Status {
                                message: format!("Downloading {name} -> ./{local_filename}..."),
                                is_error: false,
                            })
                            .await;

                        let path = PathBuf::from(&local_filename);
                        let result = match client.get_object_stream(&name).await {
                            Ok(mut download) => download_to_path(&mut download, &path).await,
                            Err(error) => Err(error.into()),
                        };
                        let status = match result {
                            Ok(written) => AppEvent::Status {
                                message: format!("Saved {written} bytes to ./{local_filename}"),
                                is_error: false,
                            },
                            Err(error) => AppEvent::Status {
                                message: format!("Download error: {error:#}"),
                                is_error: true,
                            },
                        };
                        let _ = tx.send(status).await;
                    });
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
            KeyCode::Enter => trigger_tool(app, app.selected_tool_index, task_tx),
            KeyCode::Char('p') | KeyCode::Char('P') => trigger_tool(app, 0, task_tx),
            KeyCode::Char('s') | KeyCode::Char('S') => trigger_tool(app, 1, task_tx),
            KeyCode::Char('g') | KeyCode::Char('G') => trigger_tool(app, 2, task_tx),
            KeyCode::Char('c') | KeyCode::Char('C') => trigger_tool(app, 3, task_tx),
            KeyCode::Char('t') | KeyCode::Char('T') => trigger_tool(app, 4, task_tx),
            KeyCode::Char('d') | KeyCode::Char('D') => trigger_tool(app, 5, task_tx),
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
                let endpoint = app.endpoint.clone();
                let (title, body) = if endpoint.starts_with("https://") {
                    (
                        "P2P ticket guide".to_string(),
                        "Tickets must be minted on the daemon host so the advertised TLS certificate fingerprint is pinned. Run `lg p2p ticket <DATA_DIR> --endpoint <HTTPS_ENDPOINT>` there; do not share an invented ticket.".to_string(),
                    )
                } else {
                    (
                        "P2P requires HTTPS".to_string(),
                        "This endpoint is HTTP. Configure TLS first, then mint a ticket on the daemon host with `lg p2p ticket <DATA_DIR> --endpoint <HTTPS_ENDPOINT>`.".to_string(),
                    )
                };
                let command = format!("lg p2p ticket <DATA_DIR> --endpoint {}", endpoint);
                app.modal = Modal::Guide {
                    title,
                    body,
                    copy_text: Some(command),
                };
            }
            _ => {}
        },
        ActiveTab::Metrics => {
            if let KeyCode::Char('r') = code {
                request_refresh(app, task_tx, true);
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

fn trigger_tool(app: &mut App, idx: usize, task_tx: &tokio::sync::mpsc::Sender<AppEvent>) {
    // Garbage collection previews first; only a second [G] soon after a
    // successful preview removes anything.
    let gc_confirmed = app
        .gc_confirm_until
        .is_some_and(|until| Instant::now() < until);
    if let Some(operation) = match idx {
        0 => Some(app::AdminOperation::Pack),
        1 => Some(app::AdminOperation::Scrub),
        2 => Some(app::AdminOperation::Gc {
            apply: gc_confirmed,
        }),
        3 => Some(app::AdminOperation::Compact),
        _ => None,
    } {
        if app.operation_in_flight {
            app.set_status("An admin operation is already running.", true);
            return;
        }
        app.gc_confirm_until = None;
        app.operation_in_flight = true;
        app.set_status(format!("Running {}…", operation.label()), false);
        let endpoint = app.endpoint.clone();
        let token = app.token.clone();
        let http = app.http.clone();
        let tx = task_tx.clone();
        tokio::spawn(async move {
            let result =
                app::run_admin_operation(&http, &endpoint, token.as_deref(), operation).await;
            if result.is_ok() && matches!(operation, app::AdminOperation::Gc { apply: false }) {
                let _ = tx.send(AppEvent::GcPreviewed).await;
            }
            let (message, is_error) = match result {
                Ok(message) => (message, false),
                Err(error) => (error.to_string(), true),
            };
            let _ = tx.send(AppEvent::Status { message, is_error }).await;
        });
        return;
    }

    match idx {
        4 => {
            app.modal = Modal::MintToken {
                label: "admin-access-token".to_string(),
                minted_token: None,
            };
        }
        5 => {
            if let Some(client) = app.client.clone() {
                let endpoint = app.endpoint.clone();
                let tx = task_tx.clone();
                tokio::spawn(async move {
                    match client
                        .create_drop_token("Mobile Drop", "drops/mobile", 86400, None)
                        .await
                    {
                        Ok(drop) => {
                            let ep = endpoint.trim_end_matches('/');
                            let drop_url = format!("{ep}/drop/{}", drop.id);
                            copy_to_clipboard(&drop_url);
                            let _ = tx
                                .send(AppEvent::OpenModal(Modal::MagicDrop {
                                    label: drop.label,
                                    prefix: drop.prefix,
                                    drop_url,
                                }))
                                .await;
                        }
                        Err(e) => {
                            let _ = tx
                                .send(AppEvent::Status {
                                    message: format!("Failed to create Magic Drop link: {e}"),
                                    is_error: true,
                                })
                                .await;
                        }
                    }
                });
            } else {
                app.set_status("Cannot create Magic Drop: Not connected to daemon", true);
            }
        }
        _ => {}
    }
}

fn copy_to_clipboard(text: &str) {
    let text = text.to_string();
    tokio::task::spawn_blocking(move || {
        #[cfg(not(target_os = "android"))]
        {
            if let Ok(mut clipboard) = arboard::Clipboard::new() {
                let _ = clipboard.set_text(text);
            }
        }
        #[cfg(target_os = "android")]
        {
            let _ = std::process::Command::new("termux-clipboard-set")
                .arg(text)
                .status();
        }
    });
}

/// Read size for streamed uploads; each read is one blocking file operation.
const UPLOAD_READ_CHUNK: usize = 1024 * 1024;

/// Hidden sibling path used while a download is in progress.
fn partial_path(out: &Path) -> anyhow::Result<PathBuf> {
    let file_name = out
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("{} does not name a file", out.display()))?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let partial = format!(
        ".{}.lg-partial-{}-{nonce:08x}",
        file_name.to_string_lossy(),
        std::process::id()
    );
    Ok(match out.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(partial),
        _ => PathBuf::from(partial),
    })
}

/// Stream a download to `out` without ever exposing a partial file there.
///
/// Bytes go to a hidden sibling file that is renamed over `out` only after
/// the body ended with exactly the advertised length, its BLAKE3 digest
/// matched the object's content hash (when reported), and the file was
/// flushed and synced. Any failure removes the temporary file and leaves
/// `out` untouched.
async fn download_to_path(
    download: &mut lg_sdk::ObjectDownload,
    out: &Path,
) -> anyhow::Result<u64> {
    let temp = partial_path(out)?;
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .await
        .map_err(|e| anyhow::anyhow!("cannot create {}: {e}", temp.display()))?;
    let outcome = match write_verified(download, file).await {
        Ok(written) => tokio::fs::rename(&temp, out)
            .await
            .map(|()| written)
            .map_err(Into::into),
        Err(error) => Err(error),
    };
    if outcome.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    outcome
}

async fn write_verified(
    download: &mut lg_sdk::ObjectDownload,
    file: tokio::fs::File,
) -> anyhow::Result<u64> {
    use tokio::io::AsyncWriteExt;

    // One blocking write per MiB rather than one per network chunk.
    let mut writer = tokio::io::BufWriter::with_capacity(1024 * 1024, file);
    let mut hasher = blake3::Hasher::new();
    while let Some(chunk) = download.chunk().await? {
        hasher.update(&chunk);
        writer.write_all(&chunk).await?;
    }
    writer.flush().await?;
    let file = writer.into_inner();
    file.sync_all().await?;
    // Windows refuses to rename a file that is still open.
    drop(file);

    let expected = download
        .content_hash()
        .filter(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
    if let Some(expected) = expected {
        let actual = hasher.finalize().to_hex();
        if !actual.eq_ignore_ascii_case(expected) {
            anyhow::bail!(
                "downloaded bytes hash to {actual}, but the object's content hash is {expected}"
            );
        }
    }
    Ok(download.received())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serve one canned HTTP response per connection.
    async fn spawn_raw_server(response: &'static [u8]) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0u8; 4096];
                let _ = socket.read(&mut request).await;
                let _ = socket.write_all(response).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn verified_download_replaces_the_destination() {
        let expected = blake3::hash(b"abcd").to_hex();
        let response: &'static [u8] = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nETag: \"{expected}\"\r\nConnection: close\r\n\r\nabcd"
            )
            .into_bytes()
            .into_boxed_slice(),
        );
        let endpoint = spawn_raw_server(response).await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("file.txt");
        std::fs::write(&out, b"old").unwrap();

        let client = lg_sdk::Client::new(&endpoint).unwrap();
        let mut download = client.get_object_stream("file.txt").await.unwrap();
        assert_eq!(download_to_path(&mut download, &out).await.unwrap(), 4);
        assert_eq!(std::fs::read(&out).unwrap(), b"abcd");
        assert_eq!(dir_entries(dir.path()), vec!["file.txt"]);
    }

    #[tokio::test]
    async fn failed_download_leaves_no_partial_file() {
        let truncated = spawn_raw_server(
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabcd",
        )
        .await;
        let wrong_hash = spawn_raw_server(
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nETag: \"0000000000000000000000000000000000000000000000000000000000000000\"\r\nConnection: close\r\n\r\nabcd",
        )
        .await;
        for endpoint in [truncated, wrong_hash] {
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("file.txt");
            std::fs::write(&out, b"old").unwrap();
            let client = lg_sdk::Client::new(&endpoint).unwrap();
            let mut download = client.get_object_stream("file.txt").await.unwrap();
            assert!(download_to_path(&mut download, &out).await.is_err());
            assert_eq!(std::fs::read(&out).unwrap(), b"old");
            assert_eq!(dir_entries(dir.path()), vec!["file.txt"]);
        }
    }
}
