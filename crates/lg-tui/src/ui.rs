use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, Paragraph, Row, Table, Tabs, Wrap,
};
use ratatui::Frame;

use crate::app::{ActiveTab, App, Modal};

pub fn render(f: &mut Frame, app: &App) {
    let size = f.area();

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Header & Tabs
            Constraint::Min(10),   // Content
            Constraint::Length(2), // Footer / Status bar
        ])
        .split(size);

    render_header(f, app, chunks[0]);

    match app.active_tab {
        ActiveTab::Explorer => render_explorer(f, app, chunks[1]),
        ActiveTab::Launcher => render_launcher(f, app, chunks[1]),
        ActiveTab::Metrics => render_metrics(f, app, chunks[1]),
        ActiveTab::Tools => render_tools(f, app, chunks[1]),
    }

    render_footer(f, app, chunks[2]);

    // Render active modal if any
    render_modal(f, app, size);
}

fn render_header(f: &mut Frame, app: &App, area: Rect) {
    let header_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(22),
            Constraint::Min(40),
            Constraint::Length(30),
        ])
        .split(area);

    // Title
    let title_text = vec![Line::from(vec![
        Span::styled(
            " Local",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "Garage ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("TUI ", Style::default().fg(Color::Green)),
    ])];
    let title = Paragraph::new(title_text).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded),
    );
    f.render_widget(title, header_chunks[0]);

    // Tabs
    let tab_titles = vec![
        " 1. 📁 Explorer ",
        " 2. 🚀 Launcher ",
        " 3. 📊 Metrics ",
        " 4. 🛠️ Tools ",
    ];
    let selected_tab = app.active_tab as usize;
    let tabs = Tabs::new(tab_titles)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title("Navigation"),
        )
        .select(selected_tab)
        .style(Style::default().fg(Color::DarkGray))
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    f.render_widget(tabs, header_chunks[1]);

    // Node Badge
    let (role, color) = if let Some(h) = &app.health {
        if h.role == "primary" {
            ("PRIMARY", Color::Green)
        } else {
            ("FOLLOWER", Color::Yellow)
        }
    } else {
        ("OFFLINE", Color::Red)
    };

    let lsn_text = app
        .health
        .as_ref()
        .map(|h| format!("LSN: {}", h.next_lsn))
        .unwrap_or_else(|| "LSN: -".into());

    let badge_line = Line::from(vec![
        Span::styled(
            format!(" [{role}] "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!("{lsn_text} | ")),
        Span::styled(
            if app.is_loading { "⟳" } else { "●" },
            Style::default().fg(if app.is_loading {
                Color::Yellow
            } else {
                Color::Green
            }),
        ),
    ]);
    let badge = Paragraph::new(badge_line)
        .alignment(Alignment::Right)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title("Node Status"),
        );
    f.render_widget(badge, header_chunks[2]);
}

fn render_explorer(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(area);

    // Left pane: Object List
    let items: Vec<ListItem> = if app.objects.is_empty() {
        vec![ListItem::new("  (No objects stored on this node)")]
    } else {
        app.objects
            .iter()
            .enumerate()
            .map(|(i, obj)| {
                let is_selected = i == app.selected_index;
                let size_str = obj
                    .meta
                    .as_ref()
                    .map(|m| format_bytes(m.size))
                    .unwrap_or_else(|| "-".into());

                let line = Line::from(vec![
                    Span::styled(
                        if is_selected { "▶ " } else { "  " },
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::styled("📄 ", Style::default().fg(Color::Yellow)),
                    Span::styled(
                        &obj.name,
                        if is_selected {
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(Color::Gray)
                        },
                    ),
                    Span::styled(
                        format!(" ({size_str})"),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]);
                ListItem::new(line)
            })
            .collect()
    };

    let list_title = format!(" Stored Objects ({}) ", app.objects.len());
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title(list_title),
        )
        .highlight_style(Style::default().bg(Color::Rgb(30, 40, 60)));
    f.render_widget(list, chunks[0]);

    // Right pane: Object Details & Preview
    let right_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(9), Constraint::Min(5)])
        .split(chunks[1]);

    if let Some(obj) = app.selected_object() {
        let meta_lines = if let Some(m) = &obj.meta {
            vec![
                Line::from(vec![
                    Span::styled("Name:         ", Style::default().fg(Color::Cyan)),
                    Span::styled(&obj.name, Style::default().add_modifier(Modifier::BOLD)),
                ]),
                Line::from(vec![
                    Span::styled("Size:         ", Style::default().fg(Color::Cyan)),
                    Span::raw(format!("{} ({} bytes)", format_bytes(m.size), m.size)),
                ]),
                Line::from(vec![
                    Span::styled("Version:      ", Style::default().fg(Color::Cyan)),
                    Span::raw(format!("v{}", m.version)),
                ]),
                Line::from(vec![
                    Span::styled("LSN:          ", Style::default().fg(Color::Cyan)),
                    Span::raw(format!("{}", m.lsn)),
                ]),
                Line::from(vec![
                    Span::styled("BLAKE3 Hash:  ", Style::default().fg(Color::Cyan)),
                    Span::styled(&m.content_hash, Style::default().fg(Color::Green)),
                ]),
                Line::from(vec![
                    Span::styled("Object ID:    ", Style::default().fg(Color::Cyan)),
                    Span::raw(&m.object_id),
                ]),
                Line::from(vec![
                    Span::styled("Deduplicated: ", Style::default().fg(Color::Cyan)),
                    Span::raw(if m.deduplicated { "Yes" } else { "No" }),
                ]),
            ]
        } else {
            vec![Line::from(format!("Name: {}", obj.name))]
        };

        let details = Paragraph::new(meta_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title(" Object Inspector "),
        );
        f.render_widget(details, right_chunks[0]);

        // Preview window
        let preview_text = app
            .preview_content
            .as_deref()
            .unwrap_or("(Press [P] to preview payload content)");
        let preview = Paragraph::new(preview_text)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .title(" Content Preview "),
            );
        f.render_widget(preview, right_chunks[1]);
    } else {
        let empty = Paragraph::new("Select an object to inspect details.").block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title(" Object Inspector "),
        );
        f.render_widget(empty, right_chunks[0]);
    }
}

fn render_launcher(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(14), Constraint::Min(4)])
        .split(area);

    let form = &app.launcher;

    let field_style = |idx: usize| {
        if form.active_field == idx {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        }
    };

    let checkbox = |val: bool| if val { "[X]" } else { "[ ]" };

    let lines = vec![
        Line::from(vec![
            Span::styled(
                if form.active_field == 0 { "▶ " } else { "  " },
                Style::default().fg(Color::Cyan),
            ),
            Span::styled("Data Directory:         ", field_style(0)),
            Span::styled(&form.data_dir, Style::default().fg(Color::Yellow)),
        ]),
        Line::from(vec![
            Span::styled(
                if form.active_field == 1 { "▶ " } else { "  " },
                Style::default().fg(Color::Cyan),
            ),
            Span::styled("Port:                   ", field_style(1)),
            Span::styled(&form.port, Style::default().fg(Color::Yellow)),
        ]),
        Line::from(vec![
            Span::styled(
                if form.active_field == 2 { "▶ " } else { "  " },
                Style::default().fg(Color::Cyan),
            ),
            Span::styled(
                format!("{} TLS / HTTPS:         ", checkbox(form.tls)),
                field_style(2),
            ),
            Span::styled(
                if form.tls {
                    "Enabled (auto self-signed cert)"
                } else {
                    "Disabled"
                },
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                if form.active_field == 3 { "▶ " } else { "  " },
                Style::default().fg(Color::Cyan),
            ),
            Span::styled(
                format!("{} Allow Anonymous:     ", checkbox(form.allow_anonymous)),
                field_style(3),
            ),
            Span::styled(
                if form.allow_anonymous {
                    "Allow requests without tokens"
                } else {
                    "Require bearer tokens"
                },
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                if form.active_field == 4 { "▶ " } else { "  " },
                Style::default().fg(Color::Cyan),
            ),
            Span::styled(
                format!("{} Auto-Remote Access:  ", checkbox(form.auto_remote)),
                field_style(4),
            ),
            Span::styled(
                if form.auto_remote {
                    "UPnP router port forwarding + STUN"
                } else {
                    "Local LAN only"
                },
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                if form.active_field == 5 { "▶ " } else { "  " },
                Style::default().fg(Color::Cyan),
            ),
            Span::styled("Sync Replication To:    ", field_style(5)),
            Span::styled(
                if form.sync_follower.is_empty() {
                    "(none - single node)"
                } else {
                    &form.sync_follower
                },
                Style::default().fg(Color::Yellow),
            ),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            " [↑/↓] Select Field   [Space/Enter] Edit / Toggle   [G] Copy Command ",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    let form_widget = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(" 🚀 Interactive Daemon Configuration "),
    );
    f.render_widget(form_widget, chunks[0]);

    // Generated command box
    let cmd = app.format_generated_cli();
    let cmd_box = Paragraph::new(vec![
        Line::from(Span::styled(
            "Generated CLI Command to Run:",
            Style::default().fg(Color::Green),
        )),
        Line::from(""),
        Line::from(Span::styled(
            cmd,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(" Equivalent CLI String "),
    );
    f.render_widget(cmd_box, chunks[1]);
}

fn render_metrics(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(8), Constraint::Min(8)])
        .split(area);

    // Node summary table
    let h = app.health.as_ref();
    let node_id_str = h.map(|x| x.node_id.as_str()).unwrap_or("-");
    let active_uploads_str = app.metrics.active_sessions.to_string();
    let role_str = h.map(|x| x.role.as_str()).unwrap_or("-");
    let requests_str = app.metrics.requests_total.to_string();
    let next_lsn_str = h
        .map(|x| x.next_lsn.to_string())
        .unwrap_or_else(|| "-".into());
    let bytes_in_str = format_bytes(app.metrics.bytes_in_total);
    let uptime_str = h
        .map(|x| format_uptime(x.uptime_seconds))
        .unwrap_or_else(|| "-".into());
    let bytes_out_str = format_bytes(app.metrics.bytes_out_total);

    let rows = vec![
        Row::new(vec![
            "Node ID:",
            node_id_str,
            "Active Uploads:",
            &active_uploads_str,
        ]),
        Row::new(vec!["Role:", role_str, "Total Requests:", &requests_str]),
        Row::new(vec![
            "Next LSN:",
            &next_lsn_str,
            "Data Received:",
            &bytes_in_str,
        ]),
        Row::new(vec!["Uptime:", &uptime_str, "Data Sent:", &bytes_out_str]),
    ];

    let table = Table::new(
        rows,
        [
            Constraint::Length(16),
            Constraint::Percentage(35),
            Constraint::Length(18),
            Constraint::Percentage(35),
        ],
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(" 📊 Node Health & Diagnostics "),
    );
    f.render_widget(table, chunks[0]);

    // Operations Breakdown
    let op_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(33),
            Constraint::Percentage(33),
            Constraint::Percentage(33),
        ])
        .split(chunks[1]);

    let puts_box = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("{}", app.metrics.puts_total),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("Total PUT Operations"),
    ])
    .alignment(Alignment::Center)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(" Writes "),
    );
    f.render_widget(puts_box, op_chunks[0]);

    let gets_box = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("{}", app.metrics.gets_total),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("Total GET Operations"),
    ])
    .alignment(Alignment::Center)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(" Reads "),
    );
    f.render_widget(gets_box, op_chunks[1]);

    let deletes_box = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("{}", app.metrics.deletes_total),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )),
        Line::from("Total DELETE Tombstones"),
    ])
    .alignment(Alignment::Center)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(" Deletions "),
    );
    f.render_widget(deletes_box, op_chunks[2]);
}

fn render_tools(f: &mut Frame, _app: &App, area: Rect) {
    let tools_text = vec![
        Line::from(vec![
            Span::styled(
                " [P] Pack Small Blobs:    ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Consolidate loose <256KB blobs into .pack files to reclaim inodes"),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                " [S] BLAKE3 Scrub:        ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Run immediate cryptographic verification across all chunks on disk"),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                " [G] Garbage Collect:     ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Reclaim tombstoned chunk payloads past their grace period"),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                " [T] Mint Bearer Token:   ",
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Generate a new secure authentication bearer token"),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                " [K] P2P Ticket:          ",
                Style::default()
                    .fg(Color::Blue)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("Generate or import an lg-ticket:// string for direct WAN syncing"),
        ]),
    ];

    let block = Paragraph::new(tools_text).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(" 🛠️ 1-Key Maintenance & Storage Actions "),
    );
    f.render_widget(block, area);
}

fn render_footer(f: &mut Frame, app: &App, area: Rect) {
    let (msg, is_error) = if let Some((m, err, _)) = &app.status_message {
        (m.as_str(), *err)
    } else {
        ("Press [?] for help | [Tab] Switch Tab | [Q] Quit", false)
    };

    let style = if is_error {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let line = Line::from(vec![Span::styled(format!(" {msg} "), style)]);
    let footer = Paragraph::new(line);
    f.render_widget(footer, area);
}

fn render_modal(f: &mut Frame, app: &App, area: Rect) {
    match &app.modal {
        Modal::None => {}
        Modal::Upload {
            file_path,
            object_name,
            focus_path,
        } => {
            let popup = centered_rect(60, 40, area);
            f.render_widget(Clear, popup);

            let path_style = if *focus_path {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            let name_style = if !*focus_path {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };

            let text = vec![
                Line::from(Span::styled("Local File Path:", path_style)),
                Line::from(Span::styled(
                    format!("  {file_path}"),
                    Style::default().fg(Color::Yellow),
                )),
                Line::from(""),
                Line::from(Span::styled("Destination Object Name:", name_style)),
                Line::from(Span::styled(
                    format!("  {object_name}"),
                    Style::default().fg(Color::Yellow),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    " [Tab] Switch Field   [Enter] Upload   [Esc] Cancel ",
                    Style::default().fg(Color::DarkGray),
                )),
            ];

            let block = Paragraph::new(text).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .title(" 📤 Upload File to Node "),
            );
            f.render_widget(block, popup);
        }
        Modal::DeleteConfirm { object_name } => {
            let popup = centered_rect(50, 25, area);
            f.render_widget(Clear, popup);

            let text = vec![
                Line::from("Are you sure you want to delete this object?"),
                Line::from(""),
                Line::from(Span::styled(
                    object_name,
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    " [Enter] Confirm Delete   [Esc] Cancel ",
                    Style::default().fg(Color::DarkGray),
                )),
            ];

            let block = Paragraph::new(text).alignment(Alignment::Center).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .title(" ⚠️ Confirm Tombstone "),
            );
            f.render_widget(block, popup);
        }
        Modal::MintToken {
            label,
            minted_token,
        } => {
            let popup = centered_rect(60, 35, area);
            f.render_widget(Clear, popup);

            let mut text = vec![
                Line::from("Enter Token Label:"),
                Line::from(Span::styled(
                    format!("  {label}"),
                    Style::default().fg(Color::Yellow),
                )),
                Line::from(""),
            ];

            if let Some(t) = minted_token {
                text.push(Line::from(Span::styled(
                    "Minted Bearer Token (Copied to Clipboard!):",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                )));
                text.push(Line::from(Span::styled(
                    t,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )));
                text.push(Line::from(""));
                text.push(Line::from(Span::styled(
                    " [C] Re-copy to Clipboard   [Esc/Enter] Done & Close ",
                    Style::default().fg(Color::Cyan),
                )));
            } else {
                text.push(Line::from(Span::styled(
                    " [Enter] Mint Token   [Esc] Cancel ",
                    Style::default().fg(Color::DarkGray),
                )));
            }

            let block = Paragraph::new(text).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .title(" 🔑 Mint Bearer Token "),
            );
            f.render_widget(block, popup);
        }
        Modal::P2pTicket { ticket_str } => {
            let popup = centered_rect(70, 40, area);
            f.render_widget(Clear, popup);

            let text = vec![
                Line::from("P2P WAN Replication Ticket:"),
                Line::from(""),
                Line::from(Span::styled(ticket_str, Style::default().fg(Color::Green))),
                Line::from(""),
                Line::from("Share this ticket with another node to sync directly over the WAN."),
                Line::from(""),
                Line::from(Span::styled(
                    " [Esc] Close ",
                    Style::default().fg(Color::DarkGray),
                )),
            ];

            let block = Paragraph::new(text).wrap(Wrap { trim: false }).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .title(" 🌐 P2P Replication Ticket "),
            );
            f.render_widget(block, popup);
        }
        Modal::Help => {
            let popup = centered_rect(60, 50, area);
            f.render_widget(Clear, popup);

            let text = vec![
                Line::from(Span::styled(
                    "Navigation & Global Keys:",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from("  [1-4] or [Tab]  Switch Navigation Tabs"),
                Line::from("  [↑ / ↓]         Navigate list / forms"),
                Line::from("  [R]             Refresh node data"),
                Line::from("  [Q] or [Ctrl+C] Quit application"),
                Line::from(""),
                Line::from(Span::styled(
                    "Explorer Actions:",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from("  [U]             Upload a local file"),
                Line::from("  [D]             Download selected object"),
                Line::from("  [X]             Delete / tombstone selected object"),
                Line::from("  [P]             Preview text payload inline"),
                Line::from(""),
                Line::from(Span::styled(
                    " [Esc] Close Help ",
                    Style::default().fg(Color::DarkGray),
                )),
            ];

            let block = Paragraph::new(text).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .title(" ❓ Help & Keybindings "),
            );
            f.render_widget(block, popup);
        }
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn format_uptime(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let s = secs % 60;
    if hours > 0 {
        format!("{hours}h {mins}m {s}s")
    } else if mins > 0 {
        format!("{mins}m {s}s")
    } else {
        format!("{s}s")
    }
}
