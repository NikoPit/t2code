use std::process::Command;

pub(super) fn send(title: &str, message: &str) {
    std::thread::spawn({
        let title = title.to_owned();
        let message = message.to_owned();
        move || {
            #[cfg(target_os = "macos")]
            {
                let script = format!(
                    "display notification {} with title {}",
                    apple_script_string(&message),
                    apple_script_string(&title)
                );
                let _ = Command::new("osascript").args(["-e", &script]).status();
            }
            #[cfg(target_os = "linux")]
            {
                let _ = Command::new("notify-send")
                    .args([&title, &message])
                    .status();
            }
        }
    });
}

#[cfg(target_os = "macos")]
fn apple_script_string(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', " ")
    )
}
