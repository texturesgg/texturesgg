//! Best-effort desktop notifications for background events (e.g. match found
//! while the window is unfocused). Always runs off the UI thread and silently
//! ignores missing platform notification daemons.

/// Fire a non-blocking OS desktop notification when a matchmaking opponent is
/// found.
pub fn match_found(opponent: Option<&str>) {
    let title = "Match found".to_owned();
    let body = match opponent.filter(|name| !name.is_empty()) {
        Some(name) => format!("Matched with {name} — ready to play."),
        None => "Your match is ready to play.".to_owned(),
    };
    let _ = std::thread::Builder::new()
        .name("tgg-notify".into())
        .spawn(move || send(&title, &body));
}

#[cfg(target_os = "linux")]
fn send(title: &str, body: &str) {
    let _ = std::process::Command::new("notify-send")
        .args([
            "--app-name=textures.gg",
            "--urgency=normal",
            "--",
            title,
            body,
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(target_os = "macos")]
fn send(title: &str, body: &str) {
    let _ = std::process::Command::new("osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv) sound name \"Glass\"",
            "-e",
            "end run",
            "--",
            title,
            body,
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(target_os = "windows")]
fn send(title: &str, body: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = concat!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null;",
        "[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null;",
        "$t = [System.Security.SecurityElement]::Escape($env:TGG_NOTIFY_TITLE);",
        "$b = [System.Security.SecurityElement]::Escape($env:TGG_NOTIFY_BODY);",
        "$xml = New-Object Windows.Data.Xml.Dom.XmlDocument;",
        "$xml.LoadXml(\"<toast><visual><binding template='ToastText02'><text id='1'>$t</text><text id='2'>$b</text></binding></visual></toast>\");",
        "$toast = [Windows.UI.Notifications.ToastNotification]::new($xml);",
        "[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('textures.gg').Show($toast);"
    );
    let _ = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .env("TGG_NOTIFY_TITLE", title)
        .env("TGG_NOTIFY_BODY", body)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn send(_title: &str, _body: &str) {}
