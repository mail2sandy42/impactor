use std::path::PathBuf;

use anyhow::{Error, Ok, Result};
use clap::Args;
use dialoguer::Select;
use idevice::{
    IdeviceService,
    installation_proxy::InstallationProxyClient,
    syslog_relay::SyslogRelayClient,
    usbmuxd::{UsbmuxdAddr, UsbmuxdConnection},
};
use plume_utils::{Device, Package, get_device_for_id};

#[derive(Debug, Args)]
#[command(arg_required_else_help = true)]
pub struct DeviceArgs {
    /// Device UDID to target (optional, will prompt if not provided)
    #[arg(
        short = 'u',
        long = "udid",
        value_name = "UDID",
        conflicts_with = "mac"
    )]
    pub udid: Option<String>,
    /// Install app at specified path to device (.ipa, .app)
    #[arg(short = 'i', long = "install", value_name = "PATH")]
    pub install: Option<PathBuf>,
    /// Install pairing record from specified path to device
    #[arg(
        short = 'p',
        long = "pairing",
        value_name = "MAC",
        conflicts_with = "mac",
        requires = "pairing_path"
    )]
    pub pairing: bool,
    /// Path to pairing record to install (i.e. /Documents/pairingFile.plist)
    #[arg(long = "pairing-path", value_name = "PATH", requires = "pairing")]
    pub pairing_path: Option<PathBuf>,
    /// App identifier for the app to use for pairing record installation (optional, will prompt if not provided)
    #[arg(long = "pairing-app-identifier", value_name = "IDENTIFIER")]
    pub pairing_app_identifier: Option<String>,
    /// Print the device's system log for this many seconds, such as while a watch app installs
    #[arg(long = "syslog", value_name = "SECONDS", conflicts_with = "mac")]
    pub syslog: Option<u64>,
    /// Only the syslog lines holding one of these words (comma-separated, any case); every line when unset
    #[arg(long = "grep", value_name = "WORDS", requires = "syslog")]
    pub grep: Option<String>,
    /// Install to connected Mac (arm64 only)
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[arg(short = 'm', long = "mac", value_name = "MAC", conflicts_with = "udid")]
    pub mac: bool,
}

pub async fn execute(args: DeviceArgs) -> Result<()> {
    let device = {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            if args.mac {
                Device {
                    name: "My Mac".to_string(),
                    udid: String::new(),
                    device_id: 0,
                    usbmuxd_device: None,
                    is_mac: true,
                }
            } else {
                select_device(args.udid).await?
            }
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            select_device(args.udid).await?
        }
    };

    if let Some(app_path) = args.install {
        let mut app_path = app_path;

        if !app_path.is_dir() {
            app_path = Package::new(app_path)?
                .get_package_bundle()?
                .bundle_dir()
                .clone();
        }

        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if args.mac {
            log::info!("Installing app at {:?} to connected Mac", app_path);
            plume_utils::install_app_mac(&app_path).await?;
            return Ok(());
        }

        log::info!("Installing app at {:?} to device {}", app_path, device.name);
        device
            .install_app(&app_path, |progress| async move {
                log::info!("{}", progress);
            })
            .await?;
    }

    if let Some(seconds) = args.syslog {
        print_syslog(&device, seconds, args.grep.as_deref().unwrap_or("")).await?;
    }

    if args.pairing {
        if let Some(pairing_path) = args.pairing_path {
            log::info!(
                "Installing pairing record from {:?} to device {}",
                pairing_path,
                device.name
            );
            let app_identifier = if let Some(identifier) = args.pairing_app_identifier {
                identifier
            } else {
                apps(&device).await?
            };
            device
                .install_pairing_record(&app_identifier, pairing_path.to_str().unwrap())
                .await?;
        }
    }

    Ok(())
}

pub async fn select_device(device_udid: Option<String>) -> Result<Device> {
    if let Some(udid) = device_udid {
        return Ok(get_device_for_id(&udid).await?);
    }

    let mut muxer = UsbmuxdConnection::default().await?;
    let devices = muxer.get_devices().await?;

    if devices.is_empty() {
        return Err(anyhow::anyhow!(
            "No devices connected. Please connect a device or specify a UDID with --device-udid"
        ));
    }

    let device_futures: Vec<_> = devices.into_iter().map(|d| Device::new(d)).collect();

    let devices = futures::future::join_all(device_futures).await;

    let device_names: Vec<String> = devices.iter().map(|d| d.to_string()).collect();

    let selection = Select::new()
        .with_prompt("Select a device to register and install to")
        .items(&device_names)
        .default(0)
        .interact()?;

    Ok(devices[selection].clone())
}

/// The device's system log for `seconds`, only the lines holding one of `words` (comma-separated, any case).
async fn print_syslog(device: &Device, seconds: u64, words: &str) -> Result<()> {
    let words: Vec<String> = words
        .split(',')
        .map(|w| w.trim().to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let usbmuxd = device
        .usbmuxd_device
        .clone()
        .ok_or_else(|| anyhow::anyhow!("The device is not connected over USB"))?;
    let provider = usbmuxd.to_provider(UsbmuxdAddr::from_env_var().unwrap_or_default(), "plume_syslog");
    let mut relay = SyslogRelayClient::connect(&provider)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to start the syslog relay: {}", e))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    // a phone's log never goes quiet for long, so the deadline is checked line by line
    while std::time::Instant::now() < deadline {
        let line = relay
            .next()
            .await
            .map_err(|e| anyhow::anyhow!("The syslog relay stopped: {}", e))?;
        let lower = line.to_lowercase();
        if words.is_empty() || words.iter().any(|w| lower.contains(w.as_str())) {
            println!("{line}");
        }
    }
    Ok(())
}

async fn apps(device: &Device) -> Result<String, Error> {
    const INSTALLATION_LABEL: &str = "App Installation";
    let p = device.usbmuxd_device.clone().unwrap().to_provider(
        UsbmuxdAddr::from_env_var().unwrap_or_default(),
        INSTALLATION_LABEL,
    );

    let mut lpc = InstallationProxyClient::connect(&p)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to create installation proxy client: {}", e))?;

    let ia = lpc
        .get_apps(Some("User"), None)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to get installed apps: {}", e))?;

    let app_names: Vec<String> = ia.keys().cloned().collect();

    let selection = Select::new()
        .items(&app_names)
        .default(0)
        .with_prompt("Select an installed app")
        .interact()?;

    Ok(app_names[selection].clone())
}
