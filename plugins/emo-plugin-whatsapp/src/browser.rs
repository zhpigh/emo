use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;

use crate::cdp::{CdpClient, CdpEvent};
use crate::config::{
    DEFAULT_CHROME_USER_AGENT, WhatsAppWebConfig, discover_browser_binary, ensure_profile_dir_0700,
};

const DEVTOOLS_PREFIX: &str = "DevTools listening on ";

/// Isolated headless Chromium browser instance controlled exclusively over loopback CDP.
/// Never touches the user's main Chrome profile, never steals window focus, never uses
/// the system clipboard, and runs reliably even while the desktop screen is locked.
pub struct IsolatedBrowser {
    child: Mutex<Option<Child>>,
    cdp: Arc<CdpClient>,
    session_id: String,
    profile_dir: PathBuf,
    stderr_task: Mutex<Option<JoinHandle<()>>>,
    event_rx: Mutex<Option<mpsc::Receiver<CdpEvent>>>,
}

impl IsolatedBrowser {
    pub async fn launch(config: &WhatsAppWebConfig) -> Result<Self, String> {
        ensure_profile_dir_0700(&config.profile_dir)?;
        let browser_bin = discover_browser_binary(config.browser_bin.as_deref())?;

        let mut last_err = String::new();
        for attempt in 0..3u8 {
            match Self::launch_once(&browser_bin, config).await {
                Ok(browser) => return Ok(browser),
                Err(err) => {
                    last_err = err;
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                }
            }
        }
        Err(last_err)
    }

    async fn launch_once(browser_bin: &Path, config: &WhatsAppWebConfig) -> Result<Self, String> {
        let mut cmd = Command::new(browser_bin);
        cmd.arg("--headless=new")
            .arg("--remote-debugging-port=0")
            .arg("--remote-debugging-address=127.0.0.1")
            .arg(format!("--user-data-dir={}", config.profile_dir.display()))
            .arg(format!("--user-agent={DEFAULT_CHROME_USER_AGENT}"))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-default-apps")
            .arg("--disable-extensions")
            .arg("--disable-sync")
            .arg("--disable-component-update")
            .arg("--disable-popup-blocking")
            .arg("--disable-background-timer-throttling")
            .arg("--disable-renderer-backgrounding")
            .arg("--disable-backgrounding-occluded-windows")
            .arg("--disable-gpu")
            .arg("--mute-audio")
            .arg("--disk-cache-size=1")
            .arg("--media-cache-size=1")
            .arg("--window-size=1280,900")
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to launch isolated headless Chrome: {e}"))?;

        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "headless Chrome stderr unavailable".to_owned())?;

        let mut stderr_reader = BufReader::new(stderr);
        let ws_url = match read_devtools_ws_url(&mut stderr_reader, config.startup_timeout).await {
            Ok(url) => url,
            Err(err) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(err);
            }
        };

        // Continuously drain stderr silently so Chrome never blocks on a full pipe.
        // Never write Chrome logs to disk or stdout.
        let stderr_task = tokio::spawn(async move {
            let mut sink = Vec::new();
            while let Ok(n) = stderr_reader.read_until(b'\n', &mut sink).await {
                if n == 0 {
                    break;
                }
                sink.clear();
            }
        });

        let (cdp, event_rx) = match CdpClient::connect(&ws_url, config.op_timeout).await {
            Ok(pair) => pair,
            Err(err) => {
                stderr_task.abort();
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(err);
            }
        };
        let cdp = Arc::new(cdp);

        let session_id = match cdp.attach_page_target().await {
            Ok(sid) => sid,
            Err(err) => {
                cdp.close_browser().await;
                stderr_task.abort();
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(err);
            }
        };

        if let Err(err) = cdp.navigate(&session_id, &config.web_url).await {
            cdp.close_browser().await;
            stderr_task.abort();
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(err);
        }

        Ok(Self {
            child: Mutex::new(Some(child)),
            cdp,
            session_id,
            profile_dir: config.profile_dir.clone(),
            stderr_task: Mutex::new(Some(stderr_task)),
            event_rx: Mutex::new(Some(event_rx)),
        })
    }

    pub fn cdp(&self) -> &Arc<CdpClient> {
        &self.cdp
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn profile_dir(&self) -> &Path {
        &self.profile_dir
    }

    pub async fn take_event_rx(&self) -> Option<mpsc::Receiver<CdpEvent>> {
        self.event_rx.lock().await.take()
    }

    pub async fn is_alive(&self) -> bool {
        let mut guard = self.child.lock().await;
        match guard.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    /// Gracefully closes Chromium over CDP, then terminates if still running,
    /// releasing the isolated profile directory lock deterministically.
    pub async fn shutdown(&self) {
        self.cdp.close_browser().await;
        if let Some(mut child) = self.child.lock().await.take()
            && tokio::time::timeout(Duration::from_millis(400), child.wait())
                .await
                .is_err()
        {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
        }
        if let Some(task) = self.stderr_task.lock().await.take() {
            task.abort();
        }
    }
}

async fn read_devtools_ws_url<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    timeout: Duration,
) -> Result<String, String> {
    let fut = async {
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|e| format!("failed reading Chrome stderr: {e}"))?;
            if n == 0 {
                return Err(
                    "isolated headless Chrome exited before exposing DevTools endpoint".into(),
                );
            }
            if let Some(idx) = line.find(DEVTOOLS_PREFIX) {
                let ws = line[idx + DEVTOOLS_PREFIX.len()..].trim();
                if ws.starts_with("ws://") {
                    return Ok(ws.to_owned());
                }
            }
        }
    };
    tokio::time::timeout(timeout, fut).await.map_err(|_| {
        "timed out waiting for isolated headless Chrome DevTools endpoint".to_owned()
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn parses_devtools_ws_url_from_chrome_stderr() {
        let sample = b"[0410/120000:WARNING] something\nDevTools listening on ws://127.0.0.1:54321/devtools/browser/abcd-1234\n";
        let mut cursor = std::io::Cursor::new(&sample[..]);
        let url = read_devtools_ws_url(&mut cursor, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(url, "ws://127.0.0.1:54321/devtools/browser/abcd-1234");
    }
}
