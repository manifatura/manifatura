//! Copies text to the terminal clipboard, via tmux when running in a pane.

use std::io;

pub(super) async fn copy_to_clipboard(text: &str) -> anyhow::Result<&'static str> {
    if std::env::var_os("TMUX").is_some_and(|value| !value.is_empty()) {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;

        // tmux's default set-clipboard=external ignores OSC 52 from inside a pane. Let
        // tmux load its own buffer and forward it to the attached terminal.
        let mut child = tokio::process::Command::new("tmux")
            .args(["load-buffer", "-w", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        tokio::time::timeout(std::time::Duration::from_secs(2), async move {
            let written = stdin.write_all(text.as_bytes()).await;
            drop(stdin);
            let output = child.wait_with_output().await?;
            anyhow::ensure!(
                output.status.success(),
                "tmux load-buffer failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            written?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok("tmux")
    } else {
        crossterm::execute!(
            io::stdout(),
            crossterm::clipboard::CopyToClipboard::to_clipboard_from(text)
        )?;
        Ok("the terminal clipboard")
    }
}
