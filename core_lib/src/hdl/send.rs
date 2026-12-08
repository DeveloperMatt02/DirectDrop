// Sending files to a phone without a shared network: BLE discovery + weave socket for the
// handshake, then whatever upgrade the phone offers (its Wi-Fi Direct group via the join helper,
// or the shared Wi-Fi). Progress goes out as `ChannelMessage`s with id `send_id`, kind Outbound.

use std::time::Duration;

use anyhow::anyhow;
use rand::Rng;
use tokio::io::DuplexStream;
use tokio::sync::broadcast::Sender;
use tokio_util::sync::CancellationToken;

use crate::channel::ChannelMessage;
use crate::errors::AppError;
use crate::hdl::{
    BleReceiver, MigratableStream, OutboundPayload, OutboundRequest, TransferState, TransportInfo,
    TransportMedium, TransportReason, l2cap_connect, weave_connect,
};
use crate::hdl::gatt_client::ReceiverWatch;
use crate::utils::{DeviceType, RemoteDeviceInfo};

/// A random endpoint id (4 characters from Nearby Connections' alphabet).
fn random_endpoint_id() -> [u8; 4] {
    const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    std::array::from_fn(|_| ALPHA[rng.random_range(0..ALPHA.len())])
}

/// Send `files` to `receiver` (found with `discover_receivers`; only its endpoint id is used, the
/// address comes from a fresh advertisement). Returns the final state:
/// Finished, Rejected (declined on the phone), Cancelled (`ctk`) or Disconnected.
pub async fn send_files_ble(
    adapter: &bluer::Adapter,
    receiver: &BleReceiver,
    files: Vec<String>,
    send_id: String,
    sender: Sender<ChannelMessage>,
    ctk: CancellationToken,
) -> Result<TransferState, anyhow::Error> {
    // Bluetooth link to the address the receiver advertised last (its address rotates), retried
    // on the next fresh one until CONNECT_DEADLINE.
    let deadline = tokio::time::Instant::now() + CONNECT_DEADLINE;
    let (stream, over_l2cap) = tokio::select! {
        s = connect_fresh(adapter, receiver, deadline) => s?,
        _ = ctk.cancelled() => return Ok(TransferState::Cancelled),
    };
    // With the link up, the FastInit advertisement goes off until the send ends (see
    // `FastInitPause`); QSD_FASTINIT_SEND_PAUSE=0 keeps it on.
    let _fast_init_pause = std::env::var("QSD_FASTINIT_SEND_PAUSE")
        .map(|v| v != "0")
        .unwrap_or(true)
        .then(crate::hdl::FastInitPause::hold);
    let mut or = OutboundRequest::new(
        random_endpoint_id(),
        MigratableStream::Ble(stream),
        send_id,
        sender,
        OutboundPayload::Files(files),
        RemoteDeviceInfo {
            name: receiver.name.clone().unwrap_or_default(),
            device_type: DeviceType::Phone,
        },
    );
    or.set_transport(TransportInfo::initial(if over_l2cap {
        TransportMedium::BleL2cap
    } else {
        TransportMedium::Ble
    }));
    or.set_hold_files_for_upgrade(true);
    or.set_slow_link(true);
    if over_l2cap {
        let chunk = std::env::var("QSD_L2CAP_CHUNK").ok().and_then(|c| c.parse().ok());
        or.set_chunk_size(chunk.unwrap_or(L2CAP_CHUNK_SIZE));
    }
    or.send_connection_request().await?;
    or.send_ukey2_client_init().await?;

    // After Accept the receiver usually offers its Wi-Fi link within a few seconds (sometimes
    // before its Accept, sometimes after); hold the files that long, then stream them anyway.
    let mut upgrade_settled = false;
    let mut held_since: Option<tokio::time::Instant> = None;
    loop {
        if or.files_held() {
            let since = *held_since.get_or_insert_with(tokio::time::Instant::now);
            if upgrade_settled || since.elapsed() >= UPGRADE_WAIT {
                if !upgrade_settled {
                    info!("no upgrade offer; sending over Bluetooth");
                    let medium =
                        or.state.transport.as_ref().map_or(TransportMedium::Ble, |t| t.medium);
                    let expected = crate::hdl::expected_send_medium();
                    let reason = Some(TransportReason::NoOffer);
                    or.report_transport(TransportInfo::new(medium, expected, reason)).await;
                    upgrade_settled = true;
                }
                let r = tokio::select! {
                    r = or.send_held_files() => r,
                    _ = ctk.cancelled() => return Ok(TransferState::Cancelled),
                };
                if let Err(e) = r {
                    return finish(&or, e);
                }
                continue;
            }
        }
        let wait = match held_since {
            Some(t) if or.files_held() => UPGRADE_WAIT.saturating_sub(t.elapsed()),
            _ => Duration::from_secs(3600),
        };
        // Not a timeout around handle(): that could drop it mid-frame. handle() returns at the
        // wake time and the loop sends the held files above.
        or.set_wake_at(Some(tokio::time::Instant::now() + wait));
        let r = tokio::select! {
            r = or.handle() => r,
            _ = ctk.cancelled() => {
                // Dropping `or` closes the link and leaves a joined network.
                return Ok(TransferState::Cancelled);
            }
        };
        if let Err(e) = r {
            return finish(&or, e);
        }
        if let Some(offer) = or.take_bwu_offer() {
            if let Err(e) = or.do_bwu(offer).await {
                warn!("upgrade failed, continuing over Bluetooth: {e}");
            }
            upgrade_settled = true;
        }
    }
}

/// File data per frame over a BLE L2CAP channel. Each frame must fit one L2CAP SDU (the Pixel
/// drops the link on a 64 KB chunk); 16 KB measured 46 KB/s against 38 KB/s with Nearby's 1 KB.
const L2CAP_CHUNK_SIZE: usize = 16 * 1024;

/// Longest wait for a Bluetooth link to the receiver, from listening for its advertisement to the
/// last attempt. A Pixel needs ~6 s; a Samsung that isn't on its Receive screen advertises in
/// ~13 s windows every 30-40 s, so this leaves room for the next window.
const CONNECT_DEADLINE: Duration = Duration::from_secs(60);

/// Connects to the address `receiver` (by endpoint id) advertised last during this search; when an
/// attempt fails (the phone moved to a new address), tries the next one heard, until `deadline`.
async fn connect_fresh(
    adapter: &bluer::Adapter,
    receiver: &BleReceiver,
    deadline: tokio::time::Instant,
) -> Result<(DuplexStream, bool), anyhow::Error> {
    let mut watch = ReceiverWatch::start(adapter, receiver.endpoint_id).await?;
    let mut last_err = None;
    loop {
        let (rx, age) = match tokio::time::timeout_at(deadline, watch.next()).await {
            Ok(c) => c,
            Err(_) => break,
        };
        let addr = rx.address;
        // No scanning while the link is up: see `ReceiverWatch::pause`.
        watch.pause().await;
        info!("ble link: trying {addr} (last advertisement {} ms ago)", age.as_millis());
        let started = tokio::time::Instant::now();
        match tokio::time::timeout_at(deadline, connect_once(adapter, &rx)).await {
            Ok(Ok(s)) => {
                info!("ble link: {addr} up in {} ms", started.elapsed().as_millis());
                return Ok(s);
            }
            Ok(Err(e)) => {
                info!("ble link: {addr} failed after {} ms: {e}", started.elapsed().as_millis());
                watch.failed(addr);
                last_err = Some(e);
                if let Err(e) = watch.resume().await {
                    warn!("ble link: can't scan again: {e}");
                    break;
                }
            }
            Err(_) => {
                info!("ble link: {addr} still connecting at the deadline");
                break;
            }
        }
    }
    let why = match last_err {
        Some(e) => format!("last error: {e}"),
        None => "the receiver wasn't heard advertising".into(),
    };
    Err(anyhow!("no Bluetooth link to the receiver within {}s ({why})", CONNECT_DEADLINE.as_secs()))
}

/// One link attempt: the receiver's L2CAP channel when it advertises one (faster, sets up sooner),
/// else (or if that fails) its GATT/weave socket. QSD_BLE_L2CAP=0 forces weave.
async fn connect_once(
    adapter: &bluer::Adapter,
    receiver: &BleReceiver,
) -> Result<(DuplexStream, bool), anyhow::Error> {
    let l2cap = std::env::var("QSD_BLE_L2CAP").map(|v| v != "0").unwrap_or(true);
    if l2cap && receiver.psm.is_some() {
        match l2cap_connect(adapter, receiver).await {
            Ok(s) => return Ok((s, true)),
            Err(e) => warn!("L2CAP to the receiver failed ({e}); using GATT"),
        }
    }
    weave_connect(adapter, receiver.address).await.map(|s| (s, false))
}

/// How long to hold the files after Accept for the receiver's upgrade offer.
const UPGRADE_WAIT: Duration = Duration::from_secs(10);

fn finish(
    or: &OutboundRequest<MigratableStream>,
    e: anyhow::Error,
) -> Result<TransferState, anyhow::Error> {
    let state = or.state.state.clone();
    match state {
        TransferState::Finished | TransferState::Rejected | TransferState::Cancelled => Ok(state),
        _ if matches!(e.downcast_ref(), Some(AppError::NotAnError)) => {
            Ok(TransferState::Disconnected)
        }
        _ => Err(anyhow!("{e} (in {state:?})")),
    }
}
