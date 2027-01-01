//! Desktop notification helpers with Windows toast support and a noop fallback.

/// Dispatches a desktop notification when notifications are enabled.
pub fn send_toast(title: &str, body: &str) {
    send_toast_impl(title, body);
}

#[cfg(target_os = "windows")]
fn send_toast_impl(title: &str, body: &str) {
    let script = "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
         $template = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
         $textNodes = $template.GetElementsByTagName('text'); \
         $textNodes.Item(0).AppendChild($template.CreateTextNode($env:GRID_TOAST_TITLE)) > $null; \
         $textNodes.Item(1).AppendChild($template.CreateTextNode($env:GRID_TOAST_BODY)) > $null; \
         $toast = [Windows.UI.Notifications.ToastNotification]::new($template); \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Grid').Show($toast);";

    let _ = std::process::Command::new("powershell")
        .env("GRID_TOAST_TITLE", title)
        .env("GRID_TOAST_BODY", body)
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", script])
        .spawn();
}

#[cfg(not(target_os = "windows"))]
fn send_toast_impl(_title: &str, _body: &str) {
    // Noop fallback on non-Windows targets.
}
