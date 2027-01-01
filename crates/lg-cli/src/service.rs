//! What a service manager needs to run the daemon at startup.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use clap::{Args, ValueEnum};

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Target {
    #[value(alias = "linux")]
    Systemd,
    #[value(alias = "macos")]
    Launchd,
    /// A scheduled task: `lg` is an ordinary program, which the Windows
    /// service manager would stop after 30 seconds.
    #[value(alias = "win")]
    Windows,
}

impl Target {
    const HERE: Target = if cfg!(windows) {
        Target::Windows
    } else if cfg!(target_os = "macos") {
        Target::Launchd
    } else {
        Target::Systemd
    };
}

#[derive(Args)]
pub struct GenerateArgs {
    /// Path to the data directory.
    path: PathBuf,
    /// Address to bind the HTTP server to.
    #[arg(long, default_value = "127.0.0.1:7700")]
    bind: SocketAddr,
    /// Enable TLS in the service definition.
    #[arg(long)]
    tls: bool,
    /// Key file of an encrypted vault. The service's user must be able to read
    /// it. It does not belong in the data directory, next to what it protects.
    #[arg(long)]
    key_file: Option<PathBuf>,
    /// Service manager; the one of this system by default.
    #[arg(long, value_enum)]
    target: Option<Target>,
    /// The user the daemon runs as (systemd only).
    #[arg(long, default_value = "localgarage")]
    user: String,
}

pub fn generate(args: &GenerateArgs) -> Result<String, Box<dyn std::error::Error>> {
    let target = args.target.unwrap_or(Target::HERE);
    // What is where on this system says nothing about another one.
    let plain = |path: &Path| match target == Target::HERE {
        true => full_path(path),
        false => unicode(path).map(str::to_string),
    };
    let program = if target == Target::HERE {
        plain(&std::env::current_exe()?)?
    } else if target == Target::Windows {
        r"C:\Program Files\LocalGarage\lg.exe".to_string()
    } else {
        "/usr/local/bin/lg".to_string()
    };
    let vault = plain(&args.path)?;
    let mut command = vec![
        "serve".to_string(),
        vault.clone(),
        "--bind".to_string(),
        args.bind.to_string(),
    ];
    if args.tls {
        command.push("--tls".to_string());
    }
    if let Some(key_file) = &args.key_file {
        command.extend(["--key-file".to_string(), plain(key_file)?]);
    }
    if let Some(text) = std::iter::once(&program)
        .chain(&command)
        .chain([&args.user])
        .find(|text| text.contains(char::is_control) || text.contains('"'))
    {
        return Err(format!("{text:?} cannot be written into a service definition").into());
    }
    Ok(match target {
        Target::Systemd => systemd(&program, &command, &vault, &args.user, args.bind.port()),
        Target::Launchd => launchd(&program, &command),
        Target::Windows => windows(&program, &command, &vault),
    })
}

/// The path as people write it, but complete: a service has another working
/// directory.
fn full_path(path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let full = std::fs::canonicalize(path).or_else(|_| std::path::absolute(path))?;
    let text = unicode(&full)?;
    Ok(match text.strip_prefix(r"\\?\") {
        Some(local) if !local.starts_with("UNC\\") => local.to_string(),
        _ => text.to_string(),
    })
}

fn unicode(path: &Path) -> Result<&str, Box<dyn std::error::Error>> {
    path.to_str()
        .ok_or_else(|| format!("{} is not valid Unicode", path.display()).into())
}

fn systemd(program: &str, command: &[String], vault: &str, user: &str, port: u16) -> String {
    // `%` starts a specifier, in `ExecStart=` `$` a variable as well.
    let quote = |text: &str| {
        let text = text.replace('\\', r"\\").replace('%', "%%");
        format!("\"{text}\"")
    };
    let exec: Vec<_> = std::iter::once(program)
        .chain(command.iter().map(String::as_str))
        .map(|word| quote(word).replace('$', "$$"))
        .collect();
    let low_port = if port < 1024 {
        "AmbientCapabilities=CAP_NET_BIND_SERVICE\nCapabilityBoundingSet=CAP_NET_BIND_SERVICE"
    } else {
        "CapabilityBoundingSet="
    };
    format!(
        r#"# Save this as /etc/systemd/system/localgarage.service, then:
#
#   sudo useradd --system --shell /usr/sbin/nologin {user}   # unless it exists
#   sudo chown -R {user}: '{vault}'
#   sudo systemctl daemon-reload
#   sudo systemctl enable --now localgarage
#
# Its messages: journalctl -u localgarage
# While it runs, commands that open the data directory themselves (lg token,
# lg user, lg rebuild-index, ...) need it stopped, and run as {user}.
[Unit]
Description=LocalGarage storage daemon
Wants=network-online.target
After=network-online.target

[Service]
User={user}
ExecStart={exec}
Restart=on-failure
RestartSec=5
# When stopped, the daemon finishes uploads for up to 30 seconds and then
# closes the vault.
TimeoutStopSec=60
LimitNOFILE=65536
UMask=0077
# It can write to its data directory and nowhere else.
ProtectSystem=strict
ProtectHome=read-only
ReadWritePaths={write}
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectControlGroups=yes
NoNewPrivileges=yes
RestrictSUIDSGID=yes
{low_port}

[Install]
WantedBy=multi-user.target"#,
        exec = exec.join(" "),
        write = quote(vault),
    )
}

fn launchd(program: &str, command: &[String]) -> String {
    let text = |text: &str| {
        let text = text.replace('&', "&amp;").replace('<', "&lt;");
        format!("<string>{text}</string>")
    };
    let arguments: String = std::iter::once(program)
        .chain(command.iter().map(String::as_str))
        .map(|word| format!("        {}\n", text(word)))
        .collect();
    let home = std::env::var("HOME").unwrap_or_else(|_| "/Users/YOU".to_string());
    let log = text(&format!("{home}/Library/Logs/localgarage.log"));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!--
Save this as ~/Library/LaunchAgents/com.localgarage.daemon.plist, then:

  launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.localgarage.daemon.plist

To stop it: launchctl bootout gui/$(id -u)/com.localgarage.daemon
It runs as you, from when you log in.
-->
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.localgarage.daemon</string>
    <key>ProgramArguments</key>
    <array>
{arguments}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <!-- When stopped, the daemon finishes uploads for up to 30 seconds and then
         closes the vault. -->
    <key>ExitTimeOut</key>
    <integer>60</integer>
    <!-- The usual limit of 256 open files is not enough for many clients. -->
    <key>SoftResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>8192</integer>
    </dict>
    <key>StandardOutPath</key>
    {log}
    <key>StandardErrorPath</key>
    {log}
</dict>
</plist>"#
    )
}

fn windows(program: &str, command: &[String], vault: &str) -> String {
    let quote = |text: &str| format!("'{}'", text.replace('\'', "''"));
    let arguments: Vec<_> = command
        .iter()
        .map(|word| match word.contains(' ') {
            true => format!("\"{word}\""),
            false => word.clone(),
        })
        .collect();
    format!(
        r#"# Run this in PowerShell as Administrator. It makes a scheduled task that starts
# the daemon with Windows, without anybody signed in, and looks every 5 minutes
# whether it is still running.
$account = 'NT AUTHORITY\LOCAL SERVICE'
icacls {vault} /grant "${{account}}:(OI)(CI)F" /T /Q
$action = New-ScheduledTaskAction -Execute {program} -Argument {arguments}
$triggers = @(
    (New-ScheduledTaskTrigger -AtStartup),
    (New-ScheduledTaskTrigger -Once -At (Get-Date) -RepetitionInterval (New-TimeSpan -Minutes 5))
)
$principal = New-ScheduledTaskPrincipal -UserId $account -LogonType ServiceAccount
$settings = New-ScheduledTaskSettingsSet -MultipleInstances IgnoreNew -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
Register-ScheduledTask -TaskName LocalGarage -Action $action -Trigger $triggers -Principal $principal -Settings $settings
Start-ScheduledTask -TaskName LocalGarage

# To stop it until it is enabled again:
#   Disable-ScheduledTask -TaskName LocalGarage; Stop-ScheduledTask -TaskName LocalGarage
# To remove it:
#   Stop-ScheduledTask -TaskName LocalGarage; Unregister-ScheduledTask -TaskName LocalGarage"#,
        vault = quote(vault),
        program = quote(program),
        arguments = quote(&arguments.join(" ")),
    )
}
