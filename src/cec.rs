//! HDMI-CEC power control for the TV. Uses `cec-client` (libcec, e.g. a Pulse-Eight adapter) if
//! installed, else `cec-ctl` (v4l-utils, for the kernel's /dev/cec* devices). The device is
//! `COUCHTUBE_CEC_DEVICE` (default `/dev/cec0`) and only matters for `cec-ctl`.
use anyhow::{Context, Result, bail};
use std::{
    process::Stdio,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt, process::Command};

const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, PartialEq)]
enum Tool {
    Client,
    Ctl(String),
}

fn device() -> String {
    std::env::var("COUCHTUBE_CEC_DEVICE").unwrap_or_else(|_| "/dev/cec0".into())
}

async fn installed(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok()
}

async fn tool() -> Option<Tool> {
    if installed("cec-client").await {
        return Some(Tool::Client);
    }
    let device = device();
    (installed("cec-ctl").await && std::path::Path::new(&device).exists()).then_some(Tool::Ctl(device))
}

/// Whether a CEC tool and (for the kernel interface) a device exist.
pub async fn available() -> bool {
    tool().await.is_some()
}

/// Arguments for `cec-ctl`: register as a playback device, then address the TV (logical address 0).
fn ctl_args(device: &str, on: bool) -> Vec<String> {
    let mut args = vec![format!("--device={device}"), "--playback".into(), "--skip-info".into(), "--to".into(), "0".into()];
    args.push(if on { "--image-view-on" } else { "--standby" }.into());
    args
}

pub async fn power(on: bool) -> Result<()> {
    let Some(tool) = tool().await else {
        bail!("no HDMI-CEC tool (cec-client or cec-ctl with /dev/cec0) found");
    };
    let mut command = match &tool {
        Tool::Client => {
            let mut command = Command::new("cec-client");
            // -s: one command from stdin then exit; -d 1: only errors.
            command.args(["-s", "-d", "1"]).stdin(Stdio::piped());
            command
        }
        Tool::Ctl(device) => {
            let mut command = Command::new("cec-ctl");
            command.args(ctl_args(device, on)).stdin(Stdio::null());
            command
        }
    };
    command.stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let mut child = command.spawn().context("could not start the HDMI-CEC tool")?;
    if tool == Tool::Client {
        let line = if on { "on 0\n" } else { "standby 0\n" };
        child.stdin.take().context("no stdin")?.write_all(line.as_bytes()).await?;
    }
    let status = tokio::time::timeout(TIMEOUT, child.wait())
        .await
        .context("the HDMI-CEC tool timed out")??;
    if !status.success() {
        bail!("the HDMI-CEC tool failed ({status})");
    }
    Ok(())
}

/// Keyboard idle for this long means someone has come back to the couch: the next key wakes the TV.
const IDLE: Duration = Duration::from_secs(600);

/// When the keyboard was last used, and whether a wake-up is running. `None` until the first key,
/// so the first key after CouchTube starts wakes the TV too.
static ACTIVITY: Mutex<(Option<Instant>, bool)> = Mutex::new((None, false));

/// Whether a key at `now` should wake the TV, given the last key before it.
fn should_wake(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|last| now.duration_since(last) >= IDLE)
}

/// After **Turn TV off** the next key wakes the TV again, however soon it comes.
pub fn forget_activity() {
    ACTIVITY.lock().unwrap_or_else(|p| p.into_inner()).0 = None;
}

/// A key was pressed in CouchTube. Wakes the TV in the background if the keyboard had been idle
/// (see `IDLE`) and HDMI-CEC is available; `COUCHTUBE_CEC_WAKE=off` turns this off. Returns whether
/// a wake-up was started.
pub async fn activity() -> bool {
    if std::env::var("COUCHTUBE_CEC_WAKE").is_ok_and(|v| v == "off" || v == "0") {
        return false;
    }
    let now = Instant::now();
    {
        let mut state = ACTIVITY.lock().unwrap_or_else(|p| p.into_inner());
        let wake = should_wake(state.0, now) && !state.1;
        state.0 = Some(now);
        if !wake {
            return false;
        }
        state.1 = true;
    }
    let started = available().await;
    if started {
        tokio::spawn(async {
            if let Err(err) = wake().await {
                tracing::warn!("could not wake the TV over HDMI-CEC: {err:#}");
            }
            ACTIVITY.lock().unwrap_or_else(|p| p.into_inner()).1 = false;
        });
    } else {
        ACTIVITY.lock().unwrap_or_else(|p| p.into_inner()).1 = false;
    }
    started
}

/// Switches the TV on and asks it to show this box's input (the "active source"). The second step
/// is best effort: some TVs already switch on the first.
pub async fn wake() -> Result<()> {
    power(true).await?;
    let result = match tool().await {
        Some(Tool::Client) => client("as\n").await,
        Some(Tool::Ctl(device)) => active_source_ctl(&device).await,
        None => Ok(()),
    };
    if let Err(err) = result {
        tracing::info!("the TV did not take CouchTube as its input: {err:#}");
    }
    Ok(())
}

/// One `cec-client` command (`-s`: run it and exit; `-d 1`: only errors).
async fn client(line: &str) -> Result<()> {
    let mut child = Command::new("cec-client")
        .args(["-s", "-d", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("could not start cec-client")?;
    child.stdin.take().context("no stdin")?.write_all(line.as_bytes()).await?;
    let status = tokio::time::timeout(TIMEOUT, child.wait()).await.context("cec-client timed out")??;
    if !status.success() {
        bail!("cec-client failed ({status})");
    }
    Ok(())
}

/// `cec-ctl` needs this box's physical address for Active Source: it prints it when it registers.
async fn active_source_ctl(device: &str) -> Result<()> {
    let output = tokio::time::timeout(
        TIMEOUT,
        Command::new("cec-ctl").args([format!("--device={device}"), "--playback".into()]).stdin(Stdio::null()).output(),
    )
    .await
    .context("cec-ctl timed out")??;
    let text = String::from_utf8_lossy(&output.stdout);
    let address = physical_address(&text).context("cec-ctl did not say this box's physical address")?;
    let status = tokio::time::timeout(
        TIMEOUT,
        Command::new("cec-ctl")
            .args([format!("--device={device}"), "--playback".into(), "--skip-info".into(), "--active-source".into(), format!("phys-addr={address}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await
    .context("cec-ctl timed out")??;
    if !status.success() {
        bail!("cec-ctl --active-source failed ({status})");
    }
    Ok(())
}

/// `Physical Address           : 1.0.0.0` from `cec-ctl`'s report (`f.f.f.f` means not connected).
fn physical_address(report: &str) -> Option<String> {
    let value = report.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "Physical Address").then(|| value.trim().to_owned())
    })?;
    let parts: Vec<&str> = value.split('.').collect();
    let valid = parts.len() == 4 && parts.iter().all(|p| p.len() == 1 && p.chars().all(|c| c.is_ascii_hexdigit()));
    (valid && value != "f.f.f.f").then_some(value)
}

#[cfg(test)]
mod tests {
    use super::{IDLE, ctl_args, physical_address, should_wake};
    use std::time::{Duration, Instant};

    #[test]
    fn wakes_only_after_the_keyboard_was_idle() {
        let now = Instant::now() + IDLE * 2;
        assert!(should_wake(None, now));
        assert!(!should_wake(Some(now - Duration::from_secs(30)), now));
        assert!(should_wake(Some(now - IDLE), now));
    }

    #[test]
    fn reads_the_physical_address() {
        let report = "Driver Info:\n\tDriver Name                : cec-gpio\n\tPhysical Address           : 1.0.0.0\n\tLogical Address Mask       : 0x0010\n";
        assert_eq!(physical_address(report).as_deref(), Some("1.0.0.0"));
        assert_eq!(physical_address("\tPhysical Address : f.f.f.f\n"), None);
        assert_eq!(physical_address("\tPhysical Address : 1.0.0.0;rm\n"), None);
        assert_eq!(physical_address("nothing"), None);
    }

    #[test]
    fn addresses_the_tv() {
        assert_eq!(ctl_args("/dev/cec1", false).last().unwrap(), "--standby");
        assert_eq!(ctl_args("/dev/cec1", true).last().unwrap(), "--image-view-on");
        assert!(ctl_args("/dev/cec1", true).contains(&"--device=/dev/cec1".to_string()));
    }
}
