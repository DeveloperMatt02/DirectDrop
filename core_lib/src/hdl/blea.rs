use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bluer::UuidExt;
use bluer::adv::Advertisement;
use bytes::Bytes;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const SERVICE_DATA: Bytes = Bytes::from_static(&[
    252, 18, 142, 1, 66, 0, 0, 0, 0, 0, 0, 0, 0, 0, 191, 45, 91, 160, 225, 216, 117, 36, 202, 0,
]);

const INNER_NAME: &str = "BleAdvertiser";

// Sends pause this advertisement once the Bluetooth link is up: a phone on its Receive screen (seen
// with a OnePlus Nord4) restarts its own Quick Share advertising, with a new address and a new
// GATT/L2CAP session, each time it sees it appear or vanish. Scans keep it on: a phone that isn't
// on its Receive screen (seen with a Samsung S23) only advertises as a receiver while it hears it.
static FAST_INIT_HOLDS: AtomicUsize = AtomicUsize::new(0);
static FAST_INIT_PAUSED_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);
/// How long the pause outlasts the last send, so the phone's address stays valid between attempts.
const FAST_INIT_PAUSE_TAIL: Duration = Duration::from_secs(120);

/// Keeps the 0xFE2C FastInit advertisement off while alive, and for `FAST_INIT_PAUSE_TAIL` after.
pub struct FastInitPause(());

impl FastInitPause {
    pub fn hold() -> Self {
        FAST_INIT_HOLDS.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for FastInitPause {
    fn drop(&mut self) {
        let until = Instant::now() + FAST_INIT_PAUSE_TAIL;
        if let Ok(mut p) = FAST_INIT_PAUSED_UNTIL.lock() {
            if p.is_none_or(|t| t < until) {
                *p = Some(until);
            }
        }
        FAST_INIT_HOLDS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Ends the post-send pause tail now. A new scan starts over: phones that only advertise as
/// receivers while they hear the beacon (Samsung S23) would otherwise stay invisible to it.
pub fn end_fast_init_pause_tail() {
    if let Ok(mut p) = FAST_INIT_PAUSED_UNTIL.lock() {
        *p = None;
    }
}

/// Runs the FastInit advertisement until `ctk` is cancelled. QSD_NO_FASTINIT=1 skips it
/// (diagnostics: it makes some phones restart their Quick Share advertising every few seconds).
pub async fn run_fast_init(ctk: CancellationToken) {
    if std::env::var_os("QSD_NO_FASTINIT").is_some() {
        info!("{INNER_NAME}: disabled (QSD_NO_FASTINIT)");
        return;
    }
    let blea = match BleAdvertiser::new().await {
        Ok(b) => b,
        Err(e) => {
            error!("Couldn't init {INNER_NAME}: {e}");
            return;
        }
    };
    if let Err(e) = blea.run(ctk).await {
        error!("Couldn't start {INNER_NAME}: {e}");
    }
}

fn fast_init_paused() -> bool {
    FAST_INIT_HOLDS.load(Ordering::SeqCst) > 0
        || FAST_INIT_PAUSED_UNTIL
            .lock()
            .ok()
            .and_then(|p| *p)
            .is_some_and(|t| Instant::now() < t)
}

#[derive(Debug, Clone)]
pub struct BleAdvertiser {
    adapter: Arc<bluer::Adapter>,
}

impl BleAdvertiser {
    pub async fn new() -> Result<Self, anyhow::Error> {
        let session = bluer::Session::new().await?;
        let adapter = session.default_adapter().await?;
        adapter.set_powered(true).await?;

        Ok(Self {
            adapter: Arc::new(adapter),
        })
    }

    pub async fn run(&self, ctk: CancellationToken) -> Result<(), anyhow::Error> {
        info!(
            "{INNER_NAME}: advertising on Bluetooth adapter {} with address {}",
            self.adapter.name(),
            self.adapter.address().await?
        );

        let service_uuid = Uuid::from_u16(0xFE2C);
        let mut handle = None;
        loop {
            let paused = fast_init_paused();
            if paused && handle.is_some() {
                info!("{INNER_NAME}: paused during a Bluetooth scan or send");
                handle = None;
            } else if !paused && handle.is_none() {
                match self
                    .adapter
                    .advertise(self.get_advertisement(service_uuid, SERVICE_DATA))
                    .await
                {
                    Ok(h) => handle = Some(h),
                    Err(e) => warn!("{INNER_NAME}: couldn't (re)start advertising: {e}"),
                }
            }
            tokio::select! {
                _ = ctk.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
        info!("{INNER_NAME}: tracker cancelled, returning");
        drop(handle);

        Ok(())
    }

    fn get_advertisement(&self, service_uuid: Uuid, adv_data: Bytes) -> Advertisement {
        Advertisement {
            advertisement_type: bluer::adv::Type::Broadcast,
            service_data: [(service_uuid, adv_data.into())].into(),
            ..Default::default()
        }
    }
}

// ----------------------------------------------------------------------------
// QuickShare *receiver* discovery over BLE (service UUID 0xFEF3).
//
// Unlike `BleAdvertiser` (which emits the 0xFE2C "I want to send" FastInit
// beacon during the discovery/send phase), this advertises the device as a
// discoverable Nearby Connections *endpoint* so a phone that has dropped off
// Wi-Fi during its browse phase (the Pixel "AirDrop update" behaviour) can
// still list us as a target. Once the user selects us, the phone reconnects to
// Wi-Fi and the transfer completes over the normal Wi-Fi-LAN (mDNS + TCP) path,
// which is why the advertised endpoint_id MUST match the one used by MDnsServer.
//
// The byte layout was reverse-engineered from a live capture of a Pixel 9 Pro
// advertising in "Everyone" mode. The identity/MAC/trailing-presence segments
// are reused verbatim from that capture (they are not validated for discovery);
// only the endpoint_id, device name and the length fields vary.
const RX_INNER_NAME: &str = "ReceiverAdvertiser";
const QS_SERVICE_UUID: u16 = 0xFEF3;
// 3-byte hash of the "NearbySharing" service id (matches the mDNS _FC9F5ED42C8A type).
const QS_SVC_HASH: [u8; 3] = [0xfc, 0x9f, 0x5e];
// Connections advertisement trailer after endpoint_info: bluetooth MAC(6) + extra(2).
// The MAC is our adapter's address: the phone's first connection attempt is Bluetooth Classic
// (RFCOMM, see rfcomm.rs) to exactly this address. (The original capture's MAC was a phone's.)
const QS_CONN_EXTRA: [u8; 2] = [0x00, 0x00];
// Mediums advertisement trailer: device_token(2) + extra(1) + appended presence DEs.
const QS_MEDIUMS_TRAILING: [u8; 69] = [
    0x62, 0xf1, 0x03, 0x00, 0x82, 0x3f, 0xa0, 0x17, 0xfd, 0xf1, 0x70, 0x59, 0x6e, 0x1e, 0xd3, 0x4d,
    0xe0, 0x92, 0x56, 0x4d, 0x66, 0xd4, 0x29, 0x0f, 0x0f, 0x8f, 0x15, 0x05, 0x34, 0x7b, 0x13, 0x23,
    0x01, 0xea, 0x7f, 0x92, 0xa8, 0xd8, 0xd4, 0x61, 0x84, 0x15, 0x05, 0x3f, 0x00, 0x00, 0x84, 0x15,
    0x06, 0x2d, 0x00, 0x00, 0x84, 0x15, 0x04, 0x7f, 0x1f, 0x00, 0x84, 0x15, 0x07, 0x2d, 0x1f, 0x00,
    0x83, 0x15, 0x01, 0x15, 0x7c,
];

/// Build the 0xFEF3 service data advertising this device as a QuickShare
/// receiver endpoint. `endpoint_id` must be the same 4 bytes used by MDnsServer.
pub fn receiver_service_data(
    endpoint_id: [u8; 4],
    device_type: u8,
    device_name: &str,
    bt_mac: [u8; 6],
) -> Vec<u8> {
    // Inner Nearby Share application advertisement (== the mDNS "n" TXT record):
    //   1B header: version(3b)=1 | visibility(1b)=0(visible) | device_type(3b) | reserved
    //   16B identity (2B salt + 14B metadata-key hash)
    //   1B name length + UTF-8 name (plaintext, since we're visible to "Everyone")
    // Same bytes as the mDNS "n" record (see utils::endpoint_info).
    let einfo = crate::utils::endpoint_info(device_type, device_name);

    // Nearby Connections offline BLE advertisement carrying the endpoint id + info.
    let mut data: Vec<u8> = Vec::new();
    data.push(0x23); // version(3b)=1 | pcp(5b)
    data.extend_from_slice(&QS_SVC_HASH);
    data.extend_from_slice(&endpoint_id);
    data.push(einfo.len() as u8);
    data.extend_from_slice(&einfo);
    data.extend_from_slice(&bt_mac);
    data.extend_from_slice(&QS_CONN_EXTRA);

    // Mediums BLE advertisement wrapper (+ appended presence data elements).
    let mut sd: Vec<u8> = Vec::new();
    sd.push(0x48); // version(3b)=2 | socket_version(3b)=2 | fast(1b)=0 | reserved
    sd.extend_from_slice(&QS_SVC_HASH);
    sd.extend_from_slice(&(data.len() as u32).to_be_bytes());
    sd.extend_from_slice(&data);
    sd.extend_from_slice(&QS_MEDIUMS_TRAILING);
    sd
}

#[derive(Debug, Clone)]
pub struct ReceiverAdvertiser {
    adapter: Arc<bluer::Adapter>,
    service_data: Vec<u8>,
}

impl ReceiverAdvertiser {
    pub async fn new(
        endpoint_id: [u8; 4],
        device_type: u8,
        device_name: &str,
    ) -> Result<Self, anyhow::Error> {
        let session = bluer::Session::new().await?;
        let adapter = session.default_adapter().await?;
        adapter.set_powered(true).await?;
        // Must match the advertisement served over GATT (see lib.rs: opt-in Bluetooth Classic).
        let mac = if std::env::var_os("QSD_BT_CLASSIC").is_some() {
            adapter.address().await?.0
        } else {
            [0u8; 6]
        };

        Ok(Self {
            adapter: Arc::new(adapter),
            service_data: receiver_service_data(endpoint_id, device_type, device_name, mac),
        })
    }

    pub async fn run(&self, ctk: CancellationToken) -> Result<(), anyhow::Error> {
        info!(
            "{RX_INNER_NAME}: advertising QuickShare receiver (0x{QS_SERVICE_UUID:04X}, {} bytes) on adapter {} ({})",
            self.service_data.len(),
            self.adapter.name(),
            self.adapter.address().await?
        );

        let uuid = Uuid::from_u16(QS_SERVICE_UUID);
        // A connectable advertising set is consumed when a phone connects, so
        // re-register periodically to stay discoverable for further transfers.
        loop {
            let adv = Advertisement {
                // Connectable, matching how the phone advertises as a receiver.
                advertisement_type: bluer::adv::Type::Peripheral,
                service_data: [(uuid, self.service_data.clone())].into(),
                discoverable: Some(true),
                // Advertise fast so the phone discovers and connects quickly
                // (BlueZ defaults to a slow ~1-2s interval).
                min_interval: Some(std::time::Duration::from_millis(100)),
                max_interval: Some(std::time::Duration::from_millis(150)),
                ..Default::default()
            };
            match self.adapter.advertise(adv).await {
                Ok(handle) => {
                    tokio::select! {
                        _ = ctk.cancelled() => {
                            drop(handle);
                            info!("{RX_INNER_NAME}: tracker cancelled, returning");
                            return Ok(());
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                            drop(handle);
                        }
                    }
                }
                Err(e) => {
                    // Adapter object gone (bluetoothd restarted, controller re-enumerated after a
                    // resume): retrying on it never succeeds, the caller starts over on the
                    // current default adapter.
                    if let Err(pe) = self.adapter.is_powered().await {
                        return Err(anyhow::anyhow!("advertise failed ({e}), adapter gone ({pe})"));
                    }
                    warn!("{RX_INNER_NAME}: advertise failed ({e}); retrying");
                    tokio::select! {
                        _ = ctk.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => {}
                    }
                }
            }
        }
    }
}
