use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, anyhow};
use bytes::Bytes;
use hmac::{Hmac, Mac};
use libaes::{AES_256_KEY_LEN, Cipher};
use p256::ecdh::diffie_hellman;
use p256::elliptic_curve::sec1::{FromEncodedPoint, ToEncodedPoint};
use p256::{EncodedPoint, PublicKey};
use prost::Message;
use rand::Rng;
use sha2::{Digest, Sha256, Sha512};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast::{Receiver, Sender};

use super::{
    DISCONNECT_GRACE, IDLE_TIMEOUT, InnerState, TransferState, TransportInfo, TransportMedium, read_exact_or_stall,
    write_all_or_stall,
};
use crate::channel::{self, ChannelMessage, MessageClient, TransferAction, TransferKind};
use crate::hdl::TextPayloadInfo;
use crate::hdl::info::{InternalFileInfo, TransferMetadata, TransferPayload, TransferPayloadKind};
use crate::location_nearby_connections::payload_transfer_frame::{
    PacketType, PayloadChunk, PayloadHeader, payload_header,
};
use crate::location_nearby_connections::{KeepAliveFrame, OfflineFrame, PayloadTransferFrame};
use crate::securegcm::ukey2_alert::AlertType;
use crate::securegcm::{
    DeviceToDeviceMessage, GcmMetadata, Type, Ukey2Alert, Ukey2ClientFinished, Ukey2ClientInit,
    Ukey2HandshakeCipher, Ukey2Message, Ukey2ServerInit, ukey2_message,
};
use crate::securemessage::{
    EcP256PublicKey, EncScheme, GenericPublicKey, Header, HeaderAndBody, PublicKeyType,
    SecureMessage, SigScheme,
};
use crate::sharing_nearby::wifi_credentials_metadata::SecurityType;
use crate::sharing_nearby::{paired_key_result_frame, text_metadata};
use crate::utils::{
    DeviceType, RemoteDeviceInfo, encode_point, gen_ecdsa_keypair, gen_random, get_download_dir,
    hkdf_extract_expand, stream_read_exact, to_four_digit_string,
};
use crate::{location_nearby_connections, sharing_nearby};

type HmacSha256 = Hmac<Sha256>;

const SANE_FRAME_LENGTH: i32 = 5 * 1024 * 1024;
const SANITY_DURATION: Duration = Duration::from_micros(10);

#[cfg(test)]
mod dest_name_tests {
    use super::dest_file_name;

    #[test]
    fn fixes_generic_extension_from_mime() {
        // The observed case: a PDF sent as a .tmp cache file.
        assert_eq!(
            dest_file_name("cache123.tmp", "application/pdf"),
            "cache123.pdf"
        );
        // No extension + a known MIME type → gains the right one.
        assert!(dest_file_name("noext", "application/pdf").ends_with(".pdf"));
        // A good, specific extension is left alone.
        assert_eq!(dest_file_name("photo.jpg", "image/jpeg"), "photo.jpg");
        assert_eq!(dest_file_name("real.pdf", "application/pdf"), "real.pdf");
        // Unknown/default MIME type → keep the sender's name untouched.
        assert_eq!(
            dest_file_name("data.tmp", "application/octet-stream"),
            "data.tmp"
        );
    }
}

#[cfg(test)]
mod received_file_name_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fresh_temp_dir() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rqs-inbound-names-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sender_names_cannot_leave_the_download_folder() {
        for (sent, expected) in [
            ("../../.bashrc", "bashrc"),
            ("../../../.config/autostart/x.desktop", "x.desktop"),
            ("/etc/passwd", "passwd"),
            ("/home/user/.ssh/authorized_keys", "authorized_keys"),
            ("a/b/c.txt", "c.txt"),
            ("..\\..\\win.txt", "win.txt"),
            ("..", FALLBACK_FILE_NAME),
            (".", FALLBACK_FILE_NAME),
            ("", FALLBACK_FILE_NAME),
            ("dir/", FALLBACK_FILE_NAME),
            ("   ", FALLBACK_FILE_NAME),
            (". .bashrc", "bashrc"),
            (" . . .profile", "profile"),
            (". ..", FALLBACK_FILE_NAME),
            ("draft..v2.pdf", "draft..v2.pdf"),
            ("na\0me\n.txt", "name.txt"),
            ("photo.jpg", "photo.jpg"),
            ("Ricevuta 12 novembre.pdf", "Ricevuta 12 novembre.pdf"),
            ("фото.jpg", "фото.jpg"),
        ] {
            assert_eq!(sanitize_file_name(sent), expected, "sent {sent:?}");
        }
    }

    #[test]
    fn long_names_are_cut_on_a_char_boundary_keeping_the_extension() {
        let long = format!("{}.pdf", "é".repeat(300));
        let cut = sanitize_file_name(&long);
        assert!(cut.len() <= MAX_FILE_NAME_BYTES, "{} bytes", cut.len());
        assert!(cut.ends_with(".pdf"));
        assert!(cut.starts_with('é'));
    }

    #[test]
    fn destinations_stay_in_the_folder_and_do_not_collide() {
        let dir = fresh_temp_dir();
        std::fs::write(dir.join("dup.txt"), b"already here").unwrap();
        let mut taken = HashSet::new();
        let mut got = Vec::new();
        for name in ["../../escape.txt", "/abs/evil.txt", "dup.txt", "dup.txt", "..", ""] {
            let dest = plan_destination(&dir, name, "text/plain", &taken).unwrap();
            assert_eq!(dest.parent(), Some(dir.as_path()), "{name:?} -> {dest:?}");
            assert!(taken.insert(dest.clone()), "{name:?} reused {dest:?}");
            got.push(dest.file_name().unwrap().to_string_lossy().to_string());
        }
        assert_eq!(got[0], "escape.txt");
        assert_eq!(got[1], "evil.txt");
        assert_eq!(got[2], "dup (1).txt");
        assert_eq!(got[3], "dup (2).txt");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_dangling_symlink_counts_as_taken() {
        let dir = fresh_temp_dir();
        std::os::unix::fs::symlink(dir.join("nowhere"), dir.join("link.txt")).unwrap();
        let dest = plan_destination(&dir, "link.txt", "", &HashSet::new()).unwrap();
        assert_eq!(dest, dir.join("link (1).txt"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn accept_never_overwrites_a_file_that_appeared_meanwhile() {
        let dir = fresh_temp_dir();
        let planned = plan_destination(&dir, "report.pdf", "", &HashSet::new()).unwrap();
        // Created by someone else between the consent prompt and Accept.
        std::fs::write(&planned, b"keep me").unwrap();

        let (path, _file) = create_received_file(&planned, &HashSet::new()).unwrap();

        assert_eq!(path, dir.join("report (1).pdf"));
        assert_eq!(std::fs::read(&planned).unwrap(), b"keep me");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn accept_does_not_follow_a_planted_symlink() {
        let dir = fresh_temp_dir();
        let outside = fresh_temp_dir().join("target.txt");
        std::fs::write(&outside, b"outside").unwrap();
        let planned = dir.join("x.txt");
        std::os::unix::fs::symlink(&outside, &planned).unwrap();

        let (path, _file) = create_received_file(&planned, &HashSet::new()).unwrap();

        assert_eq!(path, dir.join("x (1).txt"));
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(outside.parent().unwrap()).unwrap();
    }

    #[test]
    fn rename_at_accept_updates_the_announced_names() {
        let mut meta = Some(TransferMetadata {
            id: "t".into(),
            source: None,
            pin_code: None,
            payload_kind: TransferPayloadKind::Files,
            payload_preview: None,
            payload: Some(TransferPayload::Files(vec!["a.txt".into(), "b.txt".into()])),
            total_bytes: 0,
            ack_bytes: 0,
        });
        rename_announced_file(&mut meta, Path::new("/d/b.txt"), Path::new("/d/b (1).txt"));
        match meta.unwrap().payload {
            Some(TransferPayload::Files(names)) => assert_eq!(names, ["a.txt", "b (1).txt"]),
            other => panic!("unexpected payload {other:?}"),
        }
    }

    /// The whole introduction path, as a malicious sender would drive it.
    #[tokio::test]
    async fn introduction_with_hostile_names_plans_files_inside_the_folder() {
        let dir = fresh_temp_dir();
        // The download folder is process-wide: put it back even if the test panics.
        struct ResetDownload;
        impl Drop for ResetDownload {
            fn drop(&mut self) {
                if let Ok(mut d) = crate::CUSTOM_DOWNLOAD.write() {
                    *d = None;
                }
            }
        }
        let reset = ResetDownload;
        *crate::CUSTOM_DOWNLOAD.write().unwrap() = Some(dir.clone());

        let names = ["../../escape.txt", "/etc/passwd", "a/b.txt", "..", "", "same.txt", "same.txt"];
        let v1 = sharing_nearby::V1Frame {
            r#type: Some(sharing_nearby::v1_frame::FrameType::Introduction.into()),
            introduction: Some(sharing_nearby::IntroductionFrame {
                file_metadata: names
                    .iter()
                    .enumerate()
                    .map(|(i, n)| sharing_nearby::FileMetadata {
                        name: Some(n.to_string()),
                        payload_id: Some(i as i64 + 1),
                        size: Some(4),
                        mime_type: Some("text/plain".into()),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (tx, _) = tokio::sync::broadcast::channel(8);
        let (sock, _) = tokio::io::duplex(1024);
        let mut ir = InboundRequest::new(sock, "test".to_string(), tx);

        ir.process_introduction(&v1).await.unwrap();
        drop(reset);

        let urls: HashSet<PathBuf> =
            ir.state.transferred_files.values().map(|f| f.file_url.clone()).collect();
        assert_eq!(urls.len(), names.len(), "every file gets its own destination");
        for url in &urls {
            assert_eq!(url.parent(), Some(dir.as_path()), "{url:?}");
        }
        assert!(ir.state.transferred_files.values().all(|f| f.file.is_none()), "nothing opened before Accept");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nothing written before Accept");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn negative_file_size_is_rejected() {
        let v1 = sharing_nearby::V1Frame {
            r#type: Some(sharing_nearby::v1_frame::FrameType::Introduction.into()),
            introduction: Some(sharing_nearby::IntroductionFrame {
                file_metadata: vec![sharing_nearby::FileMetadata {
                    name: Some("x.bin".into()),
                    payload_id: Some(1),
                    size: Some(-1),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let (tx, _) = tokio::sync::broadcast::channel(8);
        let (sock, _) = tokio::io::duplex(1024);
        let mut ir = InboundRequest::new(sock, "test".to_string(), tx);
        assert!(ir.process_introduction(&v1).await.is_err());
    }
}

#[cfg(test)]
mod inbound_cleanup_tests {
    use super::*;
    use crate::hdl::info::InternalFileInfo;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fresh_temp_dir() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rqs-inbound-cleanup-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An entry as left by `accept_transfer`: the file exists on disk and the
    /// handle is open. With `created = false` the entry owns no file yet
    /// (rejection before accept).
    fn entry(dir: &PathBuf, name: &str, payload_id: i64, created: bool) -> (i64, InternalFileInfo) {
        let file_url = dir.join(name);
        let file = if created {
            std::fs::write(&file_url, b"partial").unwrap();
            Some(File::create(&file_url).unwrap())
        } else {
            None
        };
        (
            payload_id,
            InternalFileInfo {
                payload_id,
                file_url,
                bytes_transferred: 0,
                total_size: 1024,
                file,
            },
        )
    }

    #[test]
    fn keeps_completed_file_and_deletes_partial_one() {
        let dir = fresh_temp_dir();
        let mut files = HashMap::new();
        let (id_done, done) = entry(&dir, "done.bin", 1, true);
        let (id_partial, partial) = entry(&dir, "partial.bin", 2, true);
        files.insert(id_done, done);
        files.insert(id_partial, partial);
        // Mirror the chunk handler: a finished file is removed from the map.
        files.remove(&id_done);

        remove_incomplete_files(&mut files);

        assert!(files.is_empty());
        assert!(dir.join("done.bin").exists());
        assert!(!dir.join("partial.bin").exists());
        std::fs::remove_file(dir.join("done.bin")).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn nothing_created_before_accept_is_noop() {
        let dir = fresh_temp_dir();
        let mut files = HashMap::new();
        let (id, info) = entry(&dir, "never-created.bin", 7, false);
        files.insert(id, info);

        remove_incomplete_files(&mut files);

        assert!(files.is_empty());
        assert!(!dir.join("never-created.bin").exists());
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn failed_removal_does_not_panic() {
        let dir = fresh_temp_dir();
        // remove_file on a directory fails: must be logged, not panicked.
        let sub = dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let mut files = HashMap::new();
        files.insert(
            9,
            InternalFileInfo {
                payload_id: 9,
                file_url: sub.clone(),
                bytes_transferred: 0,
                total_size: 8,
                file: Some(File::create(dir.join("handle.bin")).unwrap()),
            },
        );

        remove_incomplete_files(&mut files);

        assert!(files.is_empty());
        assert!(sub.exists());
        std::fs::remove_file(dir.join("handle.bin")).unwrap();
        std::fs::remove_dir(&sub).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    fn session_with_state(state: TransferState) -> (InboundRequest<tokio::io::DuplexStream>, PathBuf) {
        let (tx, _) = tokio::sync::broadcast::channel(8);
        let (sock, _) = tokio::io::duplex(1024);
        let mut ir = InboundRequest::new(sock, "test".to_string(), tx);
        ir.state.state = state;
        let dir = fresh_temp_dir();
        let (id, info) = entry(&dir, "partial.bin", 3, true);
        ir.state.transferred_files.insert(id, info);
        (ir, dir)
    }

    #[test]
    fn cleanup_skips_finished_transfers() {
        let (mut ir, dir) = session_with_state(TransferState::Finished);

        ir.cleanup_incomplete_files();

        assert!(dir.join("partial.bin").exists());
        assert!(!ir.state.transferred_files.is_empty());
        ir.state.transferred_files.clear();
        std::fs::remove_file(dir.join("partial.bin")).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn cleanup_runs_on_cancelled_transfer() {
        let (mut ir, dir) = session_with_state(TransferState::Cancelled);

        ir.cleanup_incomplete_files();

        assert!(ir.state.transferred_files.is_empty());
        assert!(!dir.join("partial.bin").exists());
        std::fs::remove_dir(&dir).unwrap();
    }

    /// A session whose peer is still connected but never sends anything.
    fn silent_session(
        state: TransferState,
    ) -> (InboundRequest<tokio::io::DuplexStream>, tokio::io::DuplexStream, Sender<ChannelMessage>, PathBuf)
    {
        let (tx, _) = tokio::sync::broadcast::channel(64);
        let (sock, peer) = tokio::io::duplex(1024);
        let mut ir = InboundRequest::new(sock, "test".to_string(), tx.clone());
        ir.state.state = state;
        let dir = fresh_temp_dir();
        let (id, info) = entry(&dir, "partial.bin", 3, true);
        ir.state.transferred_files.insert(id, info);
        (ir, peer, tx, dir)
    }

    async fn run_until_error(ir: &mut InboundRequest<tokio::io::DuplexStream>) -> anyhow::Error {
        loop {
            if let Err(e) = ir.handle().await {
                return e;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn silent_peer_ends_the_session_and_removes_partial_files() {
        let (mut ir, _peer, _tx, dir) = silent_session(TransferState::ReceivingFiles);
        let start = tokio::time::Instant::now();

        run_until_error(&mut ir).await;

        assert_eq!(start.elapsed(), IDLE_TIMEOUT);
        assert!(!dir.join("partial.bin").exists());
        std::fs::remove_dir(&dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn other_transfers_messages_do_not_restart_the_idle_timer() {
        let (mut ir, _peer, tx, dir) = silent_session(TransferState::ReceivingFiles);
        let chatter = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let _ = tx.send(ChannelMessage {
                    id: "another-transfer".into(),
                    msg: channel::Message::Lib { action: TransferAction::TransferCancel },
                });
            }
        });
        let start = tokio::time::Instant::now();

        run_until_error(&mut ir).await;

        assert_eq!(start.elapsed(), IDLE_TIMEOUT);
        chatter.abort();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_consent_has_no_idle_limit() {
        let (mut ir, _peer, _tx, dir) = silent_session(TransferState::WaitingForUserConsent);

        let r = tokio::time::timeout(IDLE_TIMEOUT * 4, run_until_error(&mut ir)).await;

        assert!(r.is_err(), "the session ended while waiting for the user");
        drop(ir);
        std::fs::remove_dir(&dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn idle_limit_counts_from_the_end_of_consent() {
        let (mut ir, _peer, tx, dir) = silent_session(TransferState::WaitingForUserConsent);
        // The user answers after twice the idle limit; the answer wakes the channel branch.
        tokio::spawn(async move {
            tokio::time::sleep(IDLE_TIMEOUT * 2).await;
            let _ = tx.send(ChannelMessage {
                id: "another-transfer".into(),
                msg: channel::Message::Lib { action: TransferAction::ConsentAccept },
            });
        });
        ir.handle().await.unwrap();
        ir.state.state = TransferState::ReceivingFiles;
        let start = tokio::time::Instant::now();

        run_until_error(&mut ir).await;

        assert_eq!(start.elapsed(), IDLE_TIMEOUT);
        std::fs::remove_dir(&dir).unwrap();
    }

    /// The state updates the clients got.
    fn reported_states(rx: &mut tokio::sync::broadcast::Receiver<ChannelMessage>) -> Vec<TransferState> {
        let mut states = Vec::new();
        while let Ok(m) = rx.try_recv() {
            if let channel::Message::Client(MessageClient { state: Some(s), .. }) = m.msg {
                states.push(s);
            }
        }
        states
    }

    #[tokio::test]
    async fn link_lost_mid_transfer_reports_disconnected() {
        // What a BLE session sees when a notify fails: the bridge drops its end of the duplex.
        let (mut ir, peer, tx, dir) = silent_session(TransferState::ReceivingFiles);
        let mut rx = tx.subscribe();
        drop(peer);

        let e = run_until_error(&mut ir).await;
        ir.report_disconnected(&e);

        assert_eq!(reported_states(&mut rx), vec![TransferState::Disconnected]);
        assert!(!dir.join("partial.bin").exists());
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn nothing_reported_when_the_end_was_already_shown() {
        for (state, e) in [
            (TransferState::Cancelled, anyhow!(crate::errors::AppError::NotAnError)),
            // A link that fails while declining or cancelling must not turn the card into "Link lost".
            (TransferState::Cancelled, anyhow!("eof")),
            (TransferState::Rejected, anyhow!("eof")),
            (TransferState::Finished, anyhow!("eof")),
            (TransferState::Initial, anyhow!("eof")),
        ] {
            let (ir, dir) = session_with_state(state);
            let mut rx = ir.sender.subscribe();

            ir.report_disconnected(&e);

            assert!(reported_states(&mut rx).is_empty());
            drop(ir);
            let _ = std::fs::remove_file(dir.join("partial.bin"));
            std::fs::remove_dir(&dir).unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_on_a_stuck_link_still_closes_locally() {
        let (tx, _) = tokio::sync::broadcast::channel(8);
        // The peer never reads and the link holds one byte: the disconnection frame can't go out.
        let (sock, _peer) = tokio::io::duplex(1);
        let mut ir = InboundRequest::new(sock, "test".to_string(), tx.clone());
        ir.state.state = TransferState::ReceivingFiles;
        ir.state.encryption_done = false;
        let dir = fresh_temp_dir();
        let (id, info) = entry(&dir, "partial.bin", 3, true);
        ir.state.transferred_files.insert(id, info);
        tx.send(ChannelMessage {
            id: "test".into(),
            msg: channel::Message::Lib { action: TransferAction::TransferCancel },
        })
        .unwrap();
        let start = tokio::time::Instant::now();

        let e = ir.handle().await.unwrap_err();

        assert!(matches!(e.downcast_ref(), Some(crate::errors::AppError::NotAnError)));
        // Not the IDLE_TIMEOUT write stall: the grace is what ended the wait.
        assert!((DISCONNECT_GRACE..DISCONNECT_GRACE + Duration::from_secs(1)).contains(&start.elapsed()));
        assert_eq!(ir.state.state, TransferState::Cancelled);
        assert!(!dir.join("partial.bin").exists());
        std::fs::remove_dir(&dir).unwrap();
    }
}

/// Pick the on-disk name for a received file: keep the sender's name, but if its
/// extension is missing or generic (e.g. a `.tmp` cache file), fix it from the
/// declared MIME type so e.g. a PDF sent as `cache123.tmp` lands as `cache123.pdf`.
fn dest_file_name(name: &str, mime_type: &str) -> String {
    let path = std::path::Path::new(name);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    let generic = matches!(
        ext.as_deref(),
        None | Some("tmp") | Some("bin") | Some("dat")
    );
    if !generic || mime_type.is_empty() || mime_type == "application/octet-stream" {
        return name.to_string();
    }
    match mime_guess::get_mime_extensions_str(mime_type).and_then(|exts| exts.first()) {
        Some(good) => path.with_extension(good).to_string_lossy().into_owned(),
        None => name.to_string(),
    }
}

/// Longest name (in bytes) we give a received file: filesystems cap a name at 255 bytes and the
/// " (n)" conflict suffix needs room.
const MAX_FILE_NAME_BYTES: usize = 200;
/// Name used when nothing usable is left of the sender's name.
const FALLBACK_FILE_NAME: &str = "received-file";

/// The sender picks the names of the files we write, so they are untrusted input: keep only the
/// last path component (either separator), drop control characters and leading dots (so no `.`,
/// `..` or hidden files), and cap the length. The result is one plain, non-empty file name, so a
/// received file can only land directly inside the download folder.
fn sanitize_file_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = last.chars().filter(|c| !c.is_control()).collect();
    // Dots and spaces together: ". .bashrc" must not become ".bashrc".
    let cleaned = cleaned.trim_start_matches(|c: char| c == '.' || c.is_whitespace()).trim_end();
    if cleaned.is_empty() {
        return FALLBACK_FILE_NAME.to_string();
    }
    truncate_file_name(cleaned, MAX_FILE_NAME_BYTES)
}

/// Cut `name` to at most `max` bytes on a character boundary, keeping a short extension.
fn truncate_file_name(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_string();
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| e.len() < 16)
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let stem_part = &name[..name.len() - ext.len()];
    let mut stem = String::new();
    for c in stem_part.chars() {
        if stem.len() + c.len_utf8() + ext.len() > max {
            break;
        }
        stem.push(c);
    }
    format!("{stem}{ext}")
}

/// A path that exists in any form, including a dangling symlink.
fn path_taken(path: &Path, taken: &HashSet<PathBuf>) -> bool {
    taken.contains(path) || std::fs::symlink_metadata(path).is_ok()
}

/// `dir/name`, or else `dir/stem (n).ext` with the first `n` free on disk and not in `taken`
/// (the other files of the same transfer, which don't exist on disk until Accept).
fn unique_destination(dir: &Path, name: &str, taken: &HashSet<PathBuf>) -> PathBuf {
    let candidate = dir.join(name);
    if !path_taken(&candidate, taken) {
        return candidate;
    }
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = p.extension().and_then(|e| e.to_str());
    let mut counter: u64 = 1;
    loop {
        let numbered = match ext {
            Some(e) => format!("{stem} ({counter}).{e}"),
            None => format!("{stem} ({counter})"),
        };
        let candidate = dir.join(numbered);
        if !path_taken(&candidate, taken) {
            return candidate;
        }
        counter += 1;
    }
}

/// Where each announced file will be written: a sanitized name directly inside `dir`, unique
/// among existing files and among the other files of this transfer.
fn plan_destination(
    dir: &Path,
    sender_name: &str,
    mime_type: &str,
    taken: &HashSet<PathBuf>,
) -> Result<PathBuf, anyhow::Error> {
    let resolved_name = dest_file_name(&sanitize_file_name(sender_name), mime_type);
    let dest = unique_destination(dir, &resolved_name, taken);
    // Defence in depth: whatever the name was, the file must sit directly in `dir`.
    let single_component = matches!(
        dest.strip_prefix(dir).ok().map(|rel| rel.components().collect::<Vec<_>>()).as_deref(),
        Some([std::path::Component::Normal(_)])
    );
    if !single_component {
        return Err(anyhow!("Refusing file name {sender_name:?}: it would leave the download folder"));
    }
    Ok(dest)
}

/// Create a received file without ever replacing anything (O_EXCL, which also refuses a symlink
/// planted at that name). If the name was taken while the user was deciding, use the next free
/// " (n)" name instead. Returns the path actually created.
fn create_received_file(path: &Path, taken: &HashSet<PathBuf>) -> std::io::Result<(PathBuf, File)> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("received file has no parent folder"))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| std::io::Error::other("received file has no valid name"))?;
    let mut candidate = path.to_path_buf();
    for _ in 0..100 {
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                candidate = unique_destination(dir, name, taken);
            }
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other(format!("no free name for {name}")))
}

/// Keep the file names shown to the user in step with a file renamed at Accept.
fn rename_announced_file(metadata: &mut Option<TransferMetadata>, old: &Path, new: &Path) {
    let (Some(old), Some(new)) = (old.file_name(), new.file_name()) else {
        return;
    };
    let (old, new) = (old.to_string_lossy(), new.to_string_lossy());
    if let Some(TransferPayload::Files(names)) = metadata.as_mut().and_then(|m| m.payload.as_mut()) {
        if let Some(n) = names.iter_mut().find(|n| **n == old) {
            *n = new.into_owned();
        }
    }
}

/// If `buf` begins with a complete `[len][OfflineFrame]` that is a bandwidth-upgrade
/// CLIENT_INTRODUCTION, returns the peer's endpoint_id. Used by the TCP server to
/// route an upgraded connection to its in-flight BLE session instead of treating it
/// as a fresh transfer. Returns None if not (yet) a client introduction.
pub fn peek_client_introduction(buf: &[u8]) -> Option<String> {
    use location_nearby_connections::bandwidth_upgrade_negotiation_frame::EventType;
    if buf.len() < 4 {
        return None;
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len == 0 || buf.len() < 4 + len {
        return None;
    }
    let frame = OfflineFrame::decode(&buf[4..4 + len]).ok()?;
    let v1 = frame.v1?;
    if v1.r#type() != location_nearby_connections::v1_frame::FrameType::BandwidthUpgradeNegotiation
    {
        return None;
    }
    let bwu = v1.bandwidth_upgrade_negotiation?;
    if bwu.event_type() != EventType::ClientIntroduction {
        return None;
    }
    Some(bwu.client_introduction?.endpoint_id().to_string())
}

/// Delete every file tracked in `files` from disk. The map holds exactly the
/// incomplete files (completed ones are removed on their final chunk, and
/// entries registered before consent own no file yet and are skipped). The
/// open handle is closed before removing the path; failures are only logged,
/// never panicked, so cleanup can run on every error path and in Drop.
fn remove_incomplete_files(files: &mut HashMap<i64, InternalFileInfo>) {
    for (_, mut info) in files.drain() {
        if info.file.take().is_none() {
            continue;
        }
        if let Err(e) = std::fs::remove_file(&info.file_url) {
            warn!(
                "inbound: couldn't delete incomplete file {:?}: {e}",
                info.file_url
            );
        }
    }
}

/// Read one length-prefixed `[4-byte len][frame]` message from a stream (plaintext).
#[cfg(all(feature = "experimental", target_os = "linux"))]
async fn read_frame_from<R: AsyncRead + Unpin>(stream: &mut R) -> Result<Vec<u8>, anyhow::Error> {
    let mut len_buf = [0u8; 4];
    stream_read_exact(stream, &mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > SANE_FRAME_LENGTH as usize {
        return Err(anyhow!("bad frame length {len}"));
    }
    let mut data = vec![0u8; len];
    stream_read_exact(stream, &mut data).await?;
    Ok(data)
}

/// Write a length-prefixed `[4-byte len][frame]` message to a stream (plaintext).
#[cfg(all(feature = "experimental", target_os = "linux"))]
async fn send_frame_on<W: AsyncWrite + Unpin>(
    stream: &mut W,
    data: &[u8],
) -> Result<(), anyhow::Error> {
    let mut buf = Vec::with_capacity(4 + data.len());
    buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
    buf.extend_from_slice(data);
    stream.write_all(&buf).await?;
    stream.flush().await?;
    Ok(())
}

#[derive(Debug)]
pub struct InboundRequest<S = TcpStream> {
    socket: S,
    pub state: InnerState,
    sender: Sender<ChannelMessage>,
    receiver: Receiver<ChannelMessage>,
    /// Set (BLE sessions) to enable offering a Wi-Fi bandwidth upgrade once the
    /// encrypted connection is established.
    bwu_tcp_port: Option<u16>,
    /// Set by the state machine when it's time to run the bandwidth-upgrade
    /// handoff; consumed by the BLE session loop (which owns a MigratableStream).
    bwu_pending: bool,
    /// Length prefix of the next frame, filled by cancel-safe partial reads (see handle()).
    len_buf: [u8; 4],
    len_have: usize,
    /// Last time bytes arrived from the peer: the session ends `IDLE_TIMEOUT` after it (see
    /// handle_event()). Kept here rather than as a timeout around the socket read, which the
    /// channel branch would restart many times a second.
    last_activity: tokio::time::Instant,
    /// The sender's Wi-Fi IPv4 address from its ConnectionRequest (MediumMetadata), if it
    /// has one: decides between a WIFI_LAN and a WIFI_HOTSPOT bandwidth upgrade.
    peer_ip: Option<[u8; 4]>,
    /// Upgrade mediums the sender listed in its ConnectionRequest (raw proto values; empty if
    /// it listed none): explains a failed upgrade (`TransportReason::PeerUnsupported`).
    peer_mediums: Vec<i32>,
    /// Hotspot hosted for this transfer (WIFI_HOTSPOT upgrade); removed when the request ends.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    hotspot: Option<crate::hdl::HotspotGuard>,
    /// Hotspot being started in the background (takes 0.5-7 s); the handshake keeps running
    /// meanwhile, and the upgrade is offered once it is up. Blocking here made the phone time out.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    hotspot_task: Option<tokio::task::JoinHandle<Result<crate::hdl::Hotspot, anyhow::Error>>>,
}

impl<S> InboundRequest<S> {
    /// Delete partially received files after an unsuccessful transfer.
    /// Completed files were already removed from `transferred_files` when
    /// their final chunk arrived, so only incomplete files are deleted and
    /// finished multi-file transfers keep what completed. Files from other
    /// transfers are never touched: every path here was uniquely resolved
    /// ("name (1).ext") and created by this transfer.
    fn cleanup_incomplete_files(&mut self) {
        if self.state.state == TransferState::Finished {
            return;
        }
        remove_incomplete_files(&mut self.state.transferred_files);
    }
}

/// Safety net: if the session ends (error, disconnect, task abort) without
/// completing, delete the partially received files. Finished transfers are
/// untouched, and a successful bandwidth upgrade never drops the session
/// (the loop keeps running on the swapped socket), so upgraded transfers
/// are unaffected.
impl<S> Drop for InboundRequest<S> {
    fn drop(&mut self) {
        self.cleanup_incomplete_files();
        // A hotspot still being started when the request ends (transfer cancelled before the upgrade)
        // must not be left running.
        #[cfg(all(feature = "experimental", target_os = "linux"))]
        if let Some(task) = self.hotspot_task.take() {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    if let Ok(Ok(hs)) = task.await {
                        hs.stop_blocking();
                    }
                });
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> InboundRequest<S> {
    pub fn new(socket: S, id: String, sender: Sender<ChannelMessage>) -> Self {
        let receiver = sender.subscribe();

        Self {
            socket,
            state: InnerState {
                id,
                server_seq: 0,
                client_seq: 0,
                state: TransferState::Initial,
                encryption_done: true,
                ..Default::default()
            },
            sender,
            receiver,
            bwu_tcp_port: None,
            bwu_pending: false,
            len_buf: [0; 4],
            len_have: 0,
            last_activity: tokio::time::Instant::now(),
            peer_ip: None,
            peer_mediums: Vec::new(),
            #[cfg(all(feature = "experimental", target_os = "linux"))]
            hotspot: None,
            #[cfg(all(feature = "experimental", target_os = "linux"))]
            hotspot_task: None,
        }
    }

    /// Called by the session loops once handle() failed with `e`: tells the clients the transfer
    /// is over, unless it already said so (decline, cancel: NotAnError), finished, or never got
    /// past the first frame (nothing was shown).
    pub fn report_disconnected(&self, e: &anyhow::Error) {
        if matches!(e.downcast_ref(), Some(crate::errors::AppError::NotAnError))
            || matches!(
                self.state.state,
                TransferState::Initial
                    | TransferState::Finished
                    | TransferState::Rejected
                    | TransferState::Cancelled
            )
        {
            return;
        }
        let _ = self.sender.send(ChannelMessage {
            id: self.state.id.clone(),
            msg: channel::Message::Client(MessageClient {
                kind: TransferKind::Inbound,
                state: Some(TransferState::Disconnected),
                metadata: Default::default(),
                transport: self.state.transport.clone(),
            }),
        });
    }

    /// Enable Wi-Fi bandwidth upgrade for this (BLE) session.
    pub fn set_bwu_tcp_port(&mut self, port: u16) {
        self.bwu_tcp_port = Some(port);
        self.state.transport = Some(TransportInfo::initial(TransportMedium::Ble));
    }

    /// The link this session starts on (reported with the first state update).
    pub fn set_transport(&mut self, transport: TransportInfo) {
        self.state.transport = Some(transport);
    }

    /// Consume the "run the bandwidth upgrade now" flag.
    pub fn take_bwu_pending(&mut self) -> bool {
        // Upgrade only once the user accepted: the phone holds back the transfer details (and so
        // our Accept/Decline prompt) until an offered upgrade completes, which made the PIN screen
        // wait 5-15 s. The link is prepared in the background meanwhile (hotspot_task).
        if self.state.state != TransferState::ReceivingFiles {
            return false;
        }
        #[cfg(all(feature = "experimental", target_os = "linux"))]
        if self.hotspot_task.as_ref().is_some_and(|t| t.is_finished()) {
            return true;
        }
        std::mem::take(&mut self.bwu_pending)
    }

    /// Upgrade via a hotspot we host (phone not on our network), or via the shared Wi-Fi.
    /// QSD_BWU=lan|hotspot forces one.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    fn bwu_wants_hotspot(&self) -> bool {
        match std::env::var("QSD_BWU").unwrap_or_else(|_| "auto".into()).as_str() {
            "hotspot" => true,
            "lan" => false,
            // A direct link beats the shared Wi-Fi even when both devices are on it: the router
            // path crosses the air twice on one channel (measured 2.4 MB/s vs 33-37 MB/s for the
            // 80 MHz Wi-Fi Direct link, see docs/DEV_NOTES.md). LAN only without the helper.
            _ => crate::hdl::hotspot_available(),
        }
    }

    /// Build a BANDWIDTH_UPGRADE_NEGOTIATION OfflineFrame for the given event.
    fn bwu_frame(
        event_type: location_nearby_connections::bandwidth_upgrade_negotiation_frame::EventType,
        upgrade_path_info: Option<
            location_nearby_connections::bandwidth_upgrade_negotiation_frame::UpgradePathInfo,
        >,
        client_introduction: Option<
            location_nearby_connections::bandwidth_upgrade_negotiation_frame::ClientIntroduction,
        >,
    ) -> OfflineFrame {
        use location_nearby_connections::BandwidthUpgradeNegotiationFrame;
        OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::BandwidthUpgradeNegotiation
                        .into(),
                ),
                bandwidth_upgrade_negotiation: Some(BandwidthUpgradeNegotiationFrame {
                    event_type: Some(event_type.into()),
                    upgrade_path_info,
                    client_introduction,
                    client_introduction_ack: None,
                }),
                ..Default::default()
            }),
        }
    }

    /// Offer a Wi-Fi-LAN bandwidth upgrade: send an encrypted UPGRADE_PATH_AVAILABLE
    /// over the current (BLE) channel advertising our TCP ip:port.
    async fn send_upgrade_path_available(&mut self, port: u16) -> Result<(), anyhow::Error> {
        use location_nearby_connections::bandwidth_upgrade_negotiation_frame::{
            UpgradePathInfo,
            upgrade_path_info::{Medium, WifiLanSocket},
        };

        let ip = crate::utils::local_ipv4()
            .ok_or_else(|| anyhow!("no local IPv4 address for bandwidth upgrade"))?;
        info!(
            "BWU: offering WIFI_LAN upgrade at {}.{}.{}.{}:{port}",
            ip[0], ip[1], ip[2], ip[3]
        );
        self.send_upgrade_path(UpgradePathInfo {
            medium: Some(Medium::WifiLan.into()),
            wifi_lan_socket: Some(WifiLanSocket {
                ip_address: Some(ip.to_vec()),
                wifi_port: Some(port as i32),
            }),
            supports_client_introduction_ack: Some(true),
            ..Default::default()
        })
        .await
    }

    async fn send_upgrade_path(
        &mut self,
        info: location_nearby_connections::bandwidth_upgrade_negotiation_frame::UpgradePathInfo,
    ) -> Result<(), anyhow::Error> {
        use location_nearby_connections::bandwidth_upgrade_negotiation_frame::EventType;
        let frame = Self::bwu_frame(EventType::UpgradePathAvailable, Some(info), None);
        self.encrypt_and_send(&frame).await
    }

    /// Whether the sender reported an address in the same /24 as ours (same Wi-Fi network).
    fn peer_on_our_lan(&self) -> bool {
        match (self.peer_ip, crate::utils::local_ipv4()) {
            (Some(p), Some(l)) => p[..3] == l[..3] && p != [0, 0, 0, 0],
            _ => false,
        }
    }

    /// Build a plaintext CLIENT_INTRODUCTION_ACK (sent over the new TCP channel).
    fn bwu_ack_frame() -> OfflineFrame {
        use location_nearby_connections::BandwidthUpgradeNegotiationFrame;
        use location_nearby_connections::bandwidth_upgrade_negotiation_frame::{
            ClientIntroductionAck, EventType,
        };
        OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::BandwidthUpgradeNegotiation
                        .into(),
                ),
                bandwidth_upgrade_negotiation: Some(BandwidthUpgradeNegotiationFrame {
                    event_type: Some(EventType::ClientIntroductionAck.into()),
                    client_introduction_ack: Some(ClientIntroductionAck {}),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        }
    }

    /// Read one encrypted frame from the current channel and return the decrypted
    /// OfflineFrame (advancing client_seq). Used to drain the BLE channel during a
    /// bandwidth upgrade without dispatching to the payload state machine.
    async fn read_encrypted_offline_frame(&mut self) -> Result<OfflineFrame, anyhow::Error> {
        let mut len_buf = [0u8; 4];
        stream_read_exact(&mut self.socket, &mut len_buf).await?;
        self.read_encrypted_offline_frame_body(len_buf).await
    }

    /// The rest of read_encrypted_offline_frame once the length prefix has been read.
    async fn read_encrypted_offline_frame_body(
        &mut self,
        len_buf: [u8; 4],
    ) -> Result<OfflineFrame, anyhow::Error> {
        let msg_len = u32::from_be_bytes(len_buf) as usize;
        if msg_len == 0 || msg_len > SANE_FRAME_LENGTH as usize {
            return Err(anyhow!("bad frame length {msg_len}"));
        }
        let mut data = vec![0u8; msg_len];
        stream_read_exact(&mut self.socket, &mut data).await?;

        let smsg = SecureMessage::decode(&*data)?;
        let mut hmac = HmacSha256::new_from_slice(self.state.recv_hmac_key.as_ref().unwrap())?;
        hmac.update(&smsg.header_and_body);
        if !hmac
            .finalize()
            .into_bytes()
            .as_slice()
            .eq(smsg.signature.as_slice())
        {
            return Err(anyhow!("hmac!=signature"));
        }
        let header_and_body = HeaderAndBody::decode(&*smsg.header_and_body)?;
        let key = self.state.decrypt_key.as_ref().unwrap();
        let mut cipher = Cipher::new_256(key[..AES_256_KEY_LEN].try_into()?);
        cipher.set_auto_padding(true);
        let decrypted = cipher.cbc_decrypt(header_and_body.header.iv(), &header_and_body.body);
        let d2d_msg = DeviceToDeviceMessage::decode(&*decrypted)?;

        let seq = self.get_client_seq_inc().await;
        if d2d_msg.sequence_number() != seq {
            return Err(anyhow!(
                "seq invalid ({} vs {})",
                d2d_msg.sequence_number(),
                seq
            ));
        }
        Ok(OfflineFrame::decode(d2d_msg.message())?)
    }

    pub async fn handle(&mut self) -> Result<(), anyhow::Error> {
        // Every Err below ends the session (the callers break the loop on
        // the first error), so this is the single point where incomplete
        // files are deleted. A successful bandwidth upgrade never passes
        // through here with an error: do_bwu() returns Ok and the loop
        // keeps running on the swapped socket.
        let res = self.handle_event().await;
        if res.is_err() {
            self.cleanup_incomplete_files();
        }
        res
    }

    async fn handle_event(&mut self) -> Result<(), anyhow::Error> {
        // The socket branch below must be cancel-safe: the channel branch fires for every state
        // update the library broadcasts (many per second while receiving), and a cancelled
        // read_exact() would drop the bytes already read and desync the stream (transfers then
        // stalled at a random point). A single read() either completes or reads nothing, so the
        // length prefix is accumulated in self.len_buf across calls.
        //
        // While the user decides on Accept/Decline the phone has nothing to say, so the idle limit
        // only starts counting once that is over (Accept arrives in this call's channel branch).
        let idle_check = self.state.state != TransferState::WaitingForUserConsent;
        let idle_deadline = self.last_activity + IDLE_TIMEOUT;
        let r = self.handle_event_inner(idle_check, idle_deadline).await;
        if !idle_check {
            self.last_activity = tokio::time::Instant::now();
        }
        r
    }

    async fn handle_event_inner(
        &mut self,
        idle_check: bool,
        idle_deadline: tokio::time::Instant,
    ) -> Result<(), anyhow::Error> {
        tokio::select! {
            i = self.receiver.recv() => {
                match i {
                    Ok(channel_msg) => {
                        if channel_msg.id != self.state.id {
                            return Ok(());
                        }

                        if let channel::Message::Lib { action } = &channel_msg.msg {
                            debug!("inbound: got: {:?}", channel_msg);
                            match action {
                                TransferAction::ConsentAccept => {
                                    self.accept_transfer().await?;
                                },
                                TransferAction::ConsentDecline => {
                                    self.update_state(
                                        |e| {
                                            e.state = TransferState::Rejected;
                                        },
                                        true,
                                    ).await;

                                    self.reject_transfer(Some(
                                        sharing_nearby::connection_response_frame::Status::Reject
                                    )).await?;
                                    return Err(anyhow!(crate::errors::AppError::NotAnError));
                                },
                                TransferAction::TransferCancel => {
                                    self.update_state(
                                        |e| {
                                            e.state = TransferState::Cancelled;
                                        },
                                        true,
                                    ).await;
                                    self.disconnection_best_effort().await;
                                    return Err(anyhow!(crate::errors::AppError::NotAnError));
                                },
                            }
                        }

                    }
                    Err(e) => {
                        error!("inbound: channel error: {}", e);
                    }
                }
            },
            n = self.socket.read(&mut self.len_buf[self.len_have..]) => {
                let n = n?;
                if n == 0 {
                    return Err(anyhow!(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)));
                }
                self.last_activity = tokio::time::Instant::now();
                self.len_have += n;
                if self.len_have == 4 {
                    self.len_have = 0;
                    let length_buf = self.len_buf;
                    self._handle(length_buf).await?
                }
            }
            _ = tokio::time::sleep_until(idle_deadline), if idle_check => {
                return Err(anyhow!(
                    "no data from the peer for {}s ({:?})",
                    IDLE_TIMEOUT.as_secs(),
                    self.state.state
                ));
            }
        }

        Ok(())
    }

    pub async fn _handle(&mut self, length_buf: [u8; 4]) -> Result<(), anyhow::Error> {
        let msg_length = u32::from_be_bytes(length_buf) as usize;
        // Ensure the message length is not unreasonably big to avoid allocation attacks
        if msg_length > SANE_FRAME_LENGTH as usize {
            error!("Message length too big");
            return Err(anyhow!("value"));
        }

        // Allocate buffer for the actual message and read it
        let mut frame_data = vec![0u8; msg_length];
        read_exact_or_stall(&mut self.socket, &mut frame_data).await?;
        self.last_activity = tokio::time::Instant::now();

        let current_state = &self.state;
        // Now determine what will be the request type based on current state
        match current_state.state {
            TransferState::Initial => {
                debug!("Handling State::Initial frame");
                let frame = location_nearby_connections::OfflineFrame::decode(&*frame_data)?;
                let rdi = self.process_connection_request(&frame)?;
                self.peer_ip = frame
                    .v1
                    .as_ref()
                    .and_then(|v| v.connection_request.as_ref())
                    .and_then(|c| c.medium_metadata.as_ref())
                    .and_then(|m| m.ip_address.as_ref())
                    .and_then(|ip| <[u8; 4]>::try_from(ip.as_slice()).ok());
                self.peer_mediums = frame
                    .v1
                    .as_ref()
                    .and_then(|v| v.connection_request.as_ref())
                    .map(|c| c.mediums.clone())
                    .unwrap_or_default();
                info!("RemoteDeviceInfo: {:?}", &rdi);

                // Advance current state
                self.update_state(
                    |e: &mut InnerState| {
                        e.state = TransferState::ReceivedConnectionRequest;
                        e.remote_device_info = Some(rdi);
                    },
                    false,
                )
                .await;
            }
            TransferState::ReceivedConnectionRequest => {
                debug!("Handling State::ReceivedConnectionRequest frame");
                let msg = Ukey2Message::decode(&*frame_data)?;
                self.process_ukey2_client_init(&msg).await?;

                self.update_state(
                    |e: &mut InnerState| {
                        e.state = TransferState::SentUkeyServerInit;
                        e.client_init_msg_data = Some(frame_data);
                    },
                    false,
                )
                .await;
            }
            TransferState::SentUkeyServerInit => {
                debug!("Handling State::SentUkeyServerInit frame");
                let msg = Ukey2Message::decode(&*frame_data)?;
                self.process_ukey2_client_finish(&msg, &frame_data).await?;

                self.update_state(
                    |e: &mut InnerState| {
                        e.state = TransferState::ReceivedUkeyClientFinish;
                    },
                    false,
                )
                .await;
            }
            TransferState::ReceivedUkeyClientFinish => {
                debug!("Handling State::ReceivedUkeyClientFinish frame");
                let frame = location_nearby_connections::OfflineFrame::decode(&*frame_data)?;
                self.process_connection_response(&frame).await?;

                self.update_state(
                    |e: &mut InnerState| {
                        e.state = TransferState::SentConnectionResponse;
                    },
                    false,
                )
                .await;

                // The encrypted connection is up: flag a Wi-Fi bandwidth upgrade
                // (BLE sessions only). The BLE session loop runs the handoff.
                if self.bwu_tcp_port.is_some() {
                    #[cfg(all(feature = "experimental", target_os = "linux"))]
                    if self.bwu_wants_hotspot() {
                        info!("BWU: starting a hotspot in the background");
                        self.hotspot_task = Some(tokio::spawn(crate::hdl::Hotspot::start()));
                    } else {
                        self.bwu_pending = true;
                    }
                    #[cfg(not(all(feature = "experimental", target_os = "linux")))]
                    {
                        self.bwu_pending = true;
                    }
                }
            }
            _ => {
                debug!("Handling SecureMessage frame");
                let smsg = SecureMessage::decode(&*frame_data)?;
                self.decrypt_and_process_secure_message(&smsg).await?;
            }
        }

        Ok(())
    }

    fn process_connection_request(
        &self,
        frame: &location_nearby_connections::OfflineFrame,
    ) -> Result<RemoteDeviceInfo, anyhow::Error> {
        let v1_frame = frame
            .v1
            .as_ref()
            .ok_or_else(|| anyhow!("Missing required fields"))?;

        if v1_frame.r#type() != location_nearby_connections::v1_frame::FrameType::ConnectionRequest
        {
            return Err(anyhow!(format!(
                "Unexpected frame type: {:?}",
                v1_frame.r#type()
            )));
        }

        let connection_request = v1_frame
            .connection_request
            .as_ref()
            .ok_or_else(|| anyhow!("Missing required fields"))?;

        // What the phone can upgrade to (WIFI_DIRECT, WIFI_HOTSPOT, …) and its radio details:
        // decides which bandwidth upgrade we can offer when there is no shared network.
        info!(
            "ConnectionRequest: upgrade mediums={:?} medium_metadata={:?}",
            connection_request.mediums().collect::<Vec<_>>(),
            connection_request.medium_metadata
        );

        let endpoint_info = connection_request
            .endpoint_info
            .as_ref()
            .ok_or_else(|| anyhow!("Missing endpoint info"))?;

        // Check if endpoint info length is greater than 17
        if endpoint_info.len() <= 17 {
            return Err(anyhow!("Endpoint info too short"));
        }

        let device_name_length = endpoint_info[17] as usize;
        // Validate length including device name
        if endpoint_info.len() < device_name_length + 18 {
            return Err(anyhow!(
                "Endpoint info too short to contain the device name"
            ));
        }

        // Extract and validate device name based on length
        let device_name = std::str::from_utf8(&endpoint_info[18..(18 + device_name_length)])
            .map_err(|_| anyhow!("Device name is not valid UTF-8"))?;

        // Parsing the device type
        let raw_device_type = (endpoint_info[0] & 7) >> 1_usize;

        Ok(RemoteDeviceInfo {
            name: device_name.to_string(),
            device_type: DeviceType::from_raw_value(raw_device_type),
        })
    }

    async fn process_ukey2_client_init(&mut self, msg: &Ukey2Message) -> Result<(), anyhow::Error> {
        if msg.message_type() != ukey2_message::Type::ClientInit {
            self.send_ukey2_alert(AlertType::BadMessageType).await?;
            return Err(anyhow!(
                "UKey2: message_type({:?}) != ClientInit",
                msg.message_type
            ));
        }

        let client_init = match Ukey2ClientInit::decode(msg.message_data()) {
            Ok(uk2ci) => uk2ci,
            Err(e) => {
                self.send_ukey2_alert(AlertType::BadMessageData).await?;
                return Err(anyhow!("UKey2: Ukey2ClientInit::decode: {}", e));
            }
        };

        if client_init.version() != 1 {
            self.send_ukey2_alert(AlertType::BadVersion).await?;
            return Err(anyhow!("UKey2: client_init.version != 1"));
        }

        if client_init.random().len() != 32 {
            self.send_ukey2_alert(AlertType::BadRandom).await?;
            return Err(anyhow!("UKey2: client_init.random.len != 32"));
        }

        // Searching for preferred cipher commitment
        let mut found = false;
        for commitment in &client_init.cipher_commitments {
            trace!("CipherCommitment: {:?}", commitment.handshake_cipher());
            if Ukey2HandshakeCipher::P256Sha512 == commitment.handshake_cipher() {
                found = true;
                self.update_state(
                    |e| {
                        e.cipher_commitment = Some(commitment.clone());
                    },
                    false,
                )
                .await;
                break;
            }
        }

        if !found {
            self.send_ukey2_alert(AlertType::BadHandshakeCipher).await?;
            return Err(anyhow!("UKey2: badHandshakeCipher"));
        }

        if client_init.next_protocol() != "AES_256_CBC-HMAC_SHA256" {
            self.send_ukey2_alert(AlertType::BadNextProtocol).await?;
            return Err(anyhow!(
                "UKey2: badNextProtocol: {}",
                client_init.next_protocol()
            ));
        }

        let (secret_key, public_key) = gen_ecdsa_keypair();

        let encoded_point = public_key.to_encoded_point(false);
        let x = encoded_point.x().unwrap();
        let y = encoded_point.y().unwrap();

        let pkey = GenericPublicKey {
            r#type: PublicKeyType::EcP256.into(),
            ec_p256_public_key: Some(EcP256PublicKey {
                x: encode_point(Bytes::from(x.to_vec()))?,
                y: encode_point(Bytes::from(y.to_vec()))?,
            }),
            ..Default::default()
        };

        let server_init = Ukey2ServerInit {
            version: Some(1),
            random: Some(rand::rng().random::<[u8; 32]>().to_vec()),
            handshake_cipher: Some(Ukey2HandshakeCipher::P256Sha512.into()),
            public_key: Some(pkey.encode_to_vec()),
        };

        let server_init_msg = Ukey2Message {
            message_type: Some(ukey2_message::Type::ServerInit.into()),
            message_data: Some(server_init.encode_to_vec()),
        };

        let server_init_data = server_init_msg.encode_to_vec();
        self.update_state(
            |e| {
                e.private_key = Some(secret_key);
                e.public_key = Some(public_key);
                e.server_init_data = Some(server_init_data.clone());
            },
            false,
        )
        .await;

        self.send_frame(server_init_data).await?;

        Ok(())
    }

    async fn process_ukey2_client_finish(
        &mut self,
        msg: &Ukey2Message,
        frame_data: &Vec<u8>,
    ) -> Result<(), anyhow::Error> {
        if msg.message_type() != ukey2_message::Type::ClientFinish {
            self.send_ukey2_alert(AlertType::BadMessageType).await?;
            return Err(anyhow!(
                "UKey2: message_type({:?}) != ClientFinish",
                msg.message_type
            ));
        }

        let sha512 = Sha512::digest(frame_data);
        if self.state.cipher_commitment.as_ref().unwrap().commitment() != sha512.as_slice() {
            error!("cipher_commitment isn't equals to sha512(frame_data)");
            return Err(anyhow!("UKey2: cipher_commitment != sha512"));
        }

        let client_finish = match Ukey2ClientFinished::decode(msg.message_data()) {
            Ok(uk2cf) => uk2cf,
            Err(e) => {
                return Err(anyhow!("UKey2: Ukey2ClientFinished::decode: {}", e));
            }
        };

        if client_finish.public_key.is_none() {
            return Err(anyhow!("UKey2: client_finish.public_key None"));
        }

        let client_public_key = match GenericPublicKey::decode(client_finish.public_key()) {
            Ok(cpk) => cpk,
            Err(e) => {
                return Err(anyhow!("UKey2: GenericPublicKey::decode: {}", e));
            }
        };

        self.finalize_key_exchange(client_public_key).await?;

        Ok(())
    }

    async fn process_connection_response(
        &mut self,
        frame: &location_nearby_connections::OfflineFrame,
    ) -> Result<(), anyhow::Error> {
        let v1_frame = frame
            .v1
            .as_ref()
            .ok_or_else(|| anyhow!("Missing required fields"))?;

        if v1_frame.r#type() != location_nearby_connections::v1_frame::FrameType::ConnectionResponse
        {
            return Err(anyhow!(format!(
                "Unexpected frame type: {:?}",
                v1_frame.r#type()
            )));
        }

        let response = location_nearby_connections::OfflineFrame {
			version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
			v1: Some(location_nearby_connections::V1Frame {
				r#type: Some(location_nearby_connections::v1_frame::FrameType::ConnectionResponse.into()),
				connection_response: Some(location_nearby_connections::ConnectionResponseFrame {
					response: Some(location_nearby_connections::connection_response_frame::ResponseStatus::Accept.into()),
					os_info: Some(location_nearby_connections::OsInfo {
						r#type: Some(location_nearby_connections::os_info::OsType::Linux.into())
					}),
					..Default::default()
				}),
				..Default::default()
			})
		};

        self.send_frame(response.encode_to_vec()).await?;

        let paired_encryption = sharing_nearby::Frame {
            version: Some(sharing_nearby::frame::Version::V1.into()),
            v1: Some(sharing_nearby::V1Frame {
                r#type: Some(sharing_nearby::v1_frame::FrameType::PairedKeyEncryption.into()),
                paired_key_encryption: Some(sharing_nearby::PairedKeyEncryptionFrame {
                    secret_id_hash: Some(gen_random(6)),
                    signed_data: Some(gen_random(72)),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };

        self.send_encrypted_frame(&paired_encryption).await?;

        Ok(())
    }

    async fn decrypt_and_process_secure_message(
        &mut self,
        smsg: &SecureMessage,
    ) -> Result<(), anyhow::Error> {
        let mut hmac = HmacSha256::new_from_slice(self.state.recv_hmac_key.as_ref().unwrap())?;
        hmac.update(&smsg.header_and_body);
        if !hmac
            .finalize()
            .into_bytes()
            .as_slice()
            .eq(smsg.signature.as_slice())
        {
            return Err(anyhow!("hmac!=signature"));
        }

        let header_and_body = HeaderAndBody::decode(&*smsg.header_and_body)?;

        let msg_data = header_and_body.body;
        let key = self.state.decrypt_key.as_ref().unwrap();

        let mut cipher = Cipher::new_256(key[..AES_256_KEY_LEN].try_into()?);
        cipher.set_auto_padding(true);
        let decrypted = cipher.cbc_decrypt(header_and_body.header.iv(), &msg_data);

        let d2d_msg = DeviceToDeviceMessage::decode(&*decrypted)?;

        let seq = self.get_client_seq_inc().await;
        if d2d_msg.sequence_number() != seq {
            return Err(anyhow!(
                "Error d2d_msg.sequence_number invalid ({} vs {})",
                d2d_msg.sequence_number(),
                seq
            ));
        }

        let offline = location_nearby_connections::OfflineFrame::decode(d2d_msg.message())?;
        self.process_offline_frame(offline).await
    }

    /// Dispatch a decrypted OfflineFrame (payload transfers, keep-alives, …).
    /// Factored out so the bandwidth-upgrade drain can process non-BWU frames the
    /// phone keeps sending over BLE while the upgrade completes.
    async fn process_offline_frame(&mut self, offline: OfflineFrame) -> Result<(), anyhow::Error> {
        let v1_frame = offline
            .v1
            .as_ref()
            .ok_or_else(|| anyhow!("Missing required fields"))?;
        match v1_frame.r#type() {
            location_nearby_connections::v1_frame::FrameType::PayloadTransfer => {
                trace!("Received FrameType::PayloadTransfer");
                let payload_transfer = v1_frame
                    .payload_transfer
                    .as_ref()
                    .ok_or_else(|| anyhow!("Missing required fields"))?;

                let header = payload_transfer
                    .payload_header
                    .as_ref()
                    .ok_or_else(|| anyhow!("Missing required fields"))?;
                let chunk = payload_transfer
                    .payload_chunk
                    .as_ref()
                    .ok_or_else(|| anyhow!("Missing required fields"))?;

                match header.r#type() {
                    payload_header::PayloadType::Bytes => {
                        info!("Processing PayloadType::Bytes");
                        let payload_id = header.id();

                        if header.total_size() < 0 || header.total_size() > SANE_FRAME_LENGTH.into() {
                            self.state.payload_buffers.remove(&payload_id);
                            return Err(anyhow!(
                                "Payload too large: {} bytes",
                                header.total_size()
                            ));
                        }

                        self.state
                            .payload_buffers
                            .entry(payload_id)
                            .or_insert_with(|| Vec::with_capacity(header.total_size() as usize));

                        // Get the current length of the buffer, if it exists, without holding a mutable borrow.
                        let buffer_len = self.state.payload_buffers.get(&payload_id).unwrap().len();
                        if chunk.offset() != buffer_len as i64 {
                            self.state.payload_buffers.remove(&payload_id);
                            return Err(anyhow!(
                                "Unexpected chunk offset: {}, expected: {}",
                                chunk.offset(),
                                buffer_len
                            ));
                        }

                        let buffer = self.state.payload_buffers.get_mut(&payload_id).unwrap();
                        if let Some(body) = &chunk.body {
                            // The peer declared the size: never hold more than that.
                            if buffer.len().saturating_add(body.len()) > header.total_size() as usize {
                                self.state.payload_buffers.remove(&payload_id);
                                return Err(anyhow!(
                                    "Payload larger than its declared {} bytes",
                                    header.total_size()
                                ));
                            }
                            buffer.extend(body);
                        }

                        if (chunk.flags() & 1) == 1 {
                            debug!("Chunk flags & 1 == 1 ?? End of data ??");

                            if self.state.text_payload.is_some()
                                && self.state.text_payload.as_ref().unwrap().get_i64_value()
                                    == payload_id
                            {
                                info!("Transfer finished");

                                match self.state.text_payload.clone().unwrap() {
                                    TextPayloadInfo::Url(_) => {
                                        let payload = std::str::from_utf8(&buffer)?.to_owned();
                                        self.update_state(
                                            |e| {
                                                if let Some(tmd) = e.transfer_metadata.as_mut() {
                                                    tmd.payload =
                                                        Some(TransferPayload::Url(payload));
                                                }
                                            },
                                            false,
                                        )
                                        .await;
                                    }
                                    TextPayloadInfo::Text(_) => {
                                        let payload = std::str::from_utf8(&buffer)?.to_owned();
                                        self.update_state(
                                            |e| {
                                                if let Some(tmd) = e.transfer_metadata.as_mut() {
                                                    tmd.payload =
                                                        Some(TransferPayload::Text(payload));
                                                }
                                            },
                                            false,
                                        )
                                        .await;
                                    }
                                    // FIXME: ChannelMessage's structure needs to be redone as well
                                    // It needs to have TextPayloadInfo instead of TextPayloadType
                                    TextPayloadInfo::Wifi((_, ssid, security_type)) => {
                                        // ~~Payload seems to be within two DLE (0x10) characters
                                        // At least for WpaPsk, not sure about Wep~~
                                        //
                                        // Nope, that's wrong, my Wi-Fi password just happened to have 16 characters
                                        // which tripped up the previous logic.
                                        //
                                        // So, the password seems to start with 0x0A followed by a byte indicating
                                        // the password or payload length. And, the payload ends with 0x10 0x??
                                        // The last byte is sometimes 00 and other times 01
                                        fn parse_password_payload(
                                            buffer: &mut Vec<u8>,
                                        ) -> anyhow::Result<String>
                                        {
                                            if buffer.len() < 4 {
                                                anyhow::bail!("Buffer too short ({buffer:?})");
                                            }

                                            if buffer[(buffer.len() - 1) - 1] != 0x10 {
                                                anyhow::bail!(
                                                    "Buffer ({buffer:?}) doesn't ends with 0x10 0x?? as expected"
                                                );
                                            }

                                            let len = *buffer
                                                .get(1)
                                                .expect("Validated for minimum length of 4")
                                                as usize;

                                            let payload_buffer = buffer.get(2..2 + len).with_context(||anyhow!( "Buffer too short ({buffer:?}) can't retrieve payload of length {len}"))?;

                                            Ok(String::from_utf8(payload_buffer.to_owned())?)
                                        }

                                        let payload = match security_type {
                                            kind @ SecurityType::UnknownSecurityType => {
                                                kind.as_str_name().into()
                                            }
                                            SecurityType::Open => "".into(),
                                            SecurityType::WpaPsk | SecurityType::Wep => {
                                                parse_password_payload(buffer)
                                                    .inspect_err(|err| error!("{err:#}"))
                                                    .unwrap_or_default()
                                            }
                                        };

                                        self.update_state(
                                            |e| {
                                                if let Some(tmd) = e.transfer_metadata.as_mut() {
                                                    tmd.payload = Some(TransferPayload::Wifi {
                                                        ssid,
                                                        password: payload,
                                                        security_type: security_type,
                                                    });
                                                }
                                            },
                                            false,
                                        )
                                        .await;
                                    }
                                }

                                self.update_state(
                                    |e| {
                                        e.state = TransferState::Finished;
                                    },
                                    true,
                                )
                                .await;
                                self.disconnection().await?;
                                return Err(anyhow!(crate::errors::AppError::NotAnError));
                            } else {
                                let inner_frame = sharing_nearby::Frame::decode(buffer.as_slice())?;
                                self.process_transfer_setup(&inner_frame).await?;
                            }
                        }
                    }
                    payload_header::PayloadType::File => {
                        info!("Processing PayloadType::File");
                        let payload_id = header.id();

                        let file_internal = self
                            .state
                            .transferred_files
                            .get_mut(&payload_id)
                            .ok_or_else(|| {
                                anyhow!("File payload ID ({}) is not known", payload_id)
                            })?;

                        let current_offset = file_internal.bytes_transferred;
                        if chunk.offset() != current_offset {
                            return Err(anyhow!(
                                "Invalid offset into file {}, expected {}",
                                chunk.offset(),
                                current_offset
                            ));
                        }

                        let chunk_size = chunk.body().len();
                        if current_offset + chunk_size as i64 > file_internal.total_size {
                            return Err(anyhow!(
                                "Transferred file size exceeds previously specified value: {} vs {}",
                                current_offset + chunk_size as i64,
                                file_internal.total_size
                            ));
                        }

                        if !chunk.body().is_empty() {
                            // The file only exists once the user accepted: data before that is
                            // a protocol violation, not something to write (or panic on).
                            file_internal
                                .file
                                .as_ref()
                                .ok_or_else(|| {
                                    anyhow!("File payload {payload_id} sent before the transfer was accepted")
                                })?
                                .write_all_at(chunk.body(), current_offset as u64)?;
                            file_internal.bytes_transferred += chunk_size as i64;

                            self.update_state(
                                |e| {
                                    if let Some(tmd) = e.transfer_metadata.as_mut() {
                                        tmd.ack_bytes += chunk_size as u64;
                                    }
                                },
                                true,
                            )
                            .await;
                        } else if (chunk.flags() & 1) == 1 {
                            self.state.transferred_files.remove(&payload_id);
                            if self.state.transferred_files.is_empty() {
                                info!("Transfer finished");
                                self.update_state(
                                    |e| {
                                        e.state = TransferState::Finished;
                                    },
                                    true,
                                )
                                .await;
                                self.disconnection().await?;
                                return Err(anyhow!(crate::errors::AppError::NotAnError));
                            }
                        }
                    }
                    payload_header::PayloadType::Stream => {
                        error!("Unhandled PayloadType::Stream: {:?}", header.r#type())
                    }
                    payload_header::PayloadType::UnknownPayloadType => {
                        error!(
                            "Invalid PayloadType::UnknownPayloadType: {:?}",
                            header.r#type()
                        )
                    }
                }
            }
            location_nearby_connections::v1_frame::FrameType::KeepAlive => {
                trace!("Sending keepalive");
                self.send_keepalive(true).await?;
            }
            _ => {
                error!("Unhandled offline frame encrypted: {:?}", offline);
            }
        }

        Ok(())
    }

    async fn process_transfer_setup(
        &mut self,
        frame: &sharing_nearby::Frame,
    ) -> Result<(), anyhow::Error> {
        let v1_frame = frame
            .v1
            .as_ref()
            .ok_or_else(|| anyhow!("Missing required fields"))?;

        debug!(
            "process_transfer_setup: state={:?} inner frame type={:?}",
            self.state.state,
            v1_frame.r#type()
        );

        if v1_frame.r#type() == sharing_nearby::v1_frame::FrameType::Cancel {
            info!("Transfer canceled");
            self.update_state(
                |e| {
                    e.state = TransferState::Cancelled;
                },
                true,
            )
            .await;
            self.disconnection().await?;
            return Err(anyhow!(crate::errors::AppError::NotAnError));
        }

        match self.state.state {
            TransferState::SentConnectionResponse => {
                debug!("Processing State::SentConnectionResponse");
                self.process_paired_key_encryption_frame(v1_frame).await?;
                self.update_state(
                    |e| {
                        e.state = TransferState::SentPairedKeyResult;
                    },
                    false,
                )
                .await;
            }
            TransferState::SentPairedKeyResult => {
                debug!("Processing State::SentPairedKeyResult");
                self.process_paired_key_result(v1_frame).await?;
                self.update_state(
                    |e| {
                        e.state = TransferState::ReceivedPairedKeyResult;
                    },
                    false,
                )
                .await;
            }
            TransferState::ReceivedPairedKeyResult => {
                debug!("Processing State::ReceivedPairedKeyResult");
                // Newer senders (Pixel) may interleave extra frames before the
                // introduction; wait for the actual introduction instead of erroring.
                if v1_frame.introduction.is_some() {
                    self.process_introduction(v1_frame).await?;
                } else {
                    debug!(
                        "Awaiting introduction; ignoring frame type={:?}",
                        v1_frame.r#type()
                    );
                }
            }
            _ => {
                info!(
                    "Unhandled connection state in process_transfer_setup: {:?}",
                    self.state.state
                );
            }
        }

        Ok(())
    }

    async fn process_paired_key_encryption_frame(
        &mut self,
        v1_frame: &sharing_nearby::V1Frame,
    ) -> Result<(), anyhow::Error> {
        if v1_frame.paired_key_encryption.is_none() {
            return Err(anyhow!("Missing required fields"));
        }

        let paired_result = sharing_nearby::Frame {
            version: Some(sharing_nearby::frame::Version::V1.into()),
            v1: Some(sharing_nearby::V1Frame {
                r#type: Some(sharing_nearby::v1_frame::FrameType::PairedKeyResult.into()),
                paired_key_result: Some(sharing_nearby::PairedKeyResultFrame {
                    status: Some(paired_key_result_frame::Status::Unable.into()),
                }),
                ..Default::default()
            }),
        };

        self.send_encrypted_frame(&paired_result).await?;

        Ok(())
    }

    async fn process_paired_key_result(
        &self,
        v1_frame: &sharing_nearby::V1Frame,
    ) -> Result<(), anyhow::Error> {
        if v1_frame.paired_key_result.is_none() {
            return Err(anyhow!("Missing required fields"));
        }

        Ok(())
    }

    async fn process_introduction(
        &mut self,
        v1_frame: &sharing_nearby::V1Frame,
    ) -> Result<(), anyhow::Error> {
        let introduction = v1_frame
            .introduction
            .as_ref()
            .ok_or_else(|| anyhow!("Missing required fields"))?;

        // No need to inform the channel here, we'll do it anyway with files info
        self.update_state(
            |e| {
                e.state = TransferState::WaitingForUserConsent;
            },
            false,
        )
        .await;

        if !introduction.file_metadata.is_empty() && introduction.text_metadata.is_empty() {
            trace!("process_introduction: handling file_metadata");
            let mut files_name = Vec::with_capacity(introduction.file_metadata.len());
            let mut total_bytes: u64 = 0;
            let download_dir = get_download_dir();
            // Destinations already given to earlier files of this transfer (not on disk yet).
            let mut taken = HashSet::new();

            for file in &introduction.file_metadata {
                if file.size() < 0 {
                    return Err(anyhow!(
                        "File payload {} announced a negative size",
                        file.payload_id()
                    ));
                }
                if self.state.transferred_files.contains_key(&file.payload_id()) {
                    return Err(anyhow!("File payload {} announced twice", file.payload_id()));
                }
                // Name conflicts resolve the usual way: lorem.txt, lorem (1).txt, ...
                let dest = plan_destination(&download_dir, file.name(), file.mime_type(), &taken)?;
                info!("File name: {:?} -> destination {:?}", file.name(), dest);
                taken.insert(dest.clone());

                let info = InternalFileInfo {
                    payload_id: file.payload_id(),
                    file_url: dest,
                    bytes_transferred: 0,
                    total_size: file.size(),
                    file: None,
                };
                total_bytes = total_bytes
                    .checked_add(info.total_size as u64)
                    .ok_or_else(|| anyhow!("Announced file sizes overflow"))?;
                // The name actually written (after "name (1).ext" conflict renaming).
                let written_name = info
                    .file_url
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| FALLBACK_FILE_NAME.to_string());
                self.state.transferred_files.insert(file.payload_id(), info);
                files_name.push(written_name);
            }

            let metadata = TransferMetadata {
                id: self.state.id.clone(),
                source: self.state.remote_device_info.clone(),
                payload_kind: TransferPayloadKind::Files,
                payload_preview: Default::default(),
                payload: Some(TransferPayload::Files(files_name)),
                pin_code: self.state.pin_code.clone(),
                total_bytes,
                ack_bytes: Default::default(),
            };

            info!("Asking for user consent: {:?}", metadata);
            self.update_state(
                |e| {
                    e.transfer_metadata = Some(metadata);
                },
                true,
            )
            .await;
        } else if introduction.text_metadata.len() == 1 {
            trace!("process_introduction: handling text_metadata");
            let meta = introduction.text_metadata.first().unwrap();

            match meta.r#type() {
                text_metadata::Type::Url => {
                    let metadata = TransferMetadata {
                        id: self.state.id.clone(),
                        source: self.state.remote_device_info.clone(),
                        payload_kind: TransferPayloadKind::Url,
                        payload_preview: Some(meta.text_title.clone().unwrap_or_default()),
                        pin_code: self.state.pin_code.clone(),
                        payload: Default::default(),
                        total_bytes: Default::default(),
                        ack_bytes: Default::default(),
                    };

                    info!("Asking for user consent: {:?}", metadata);
                    self.update_state(
                        |e| {
                            e.text_payload = Some(TextPayloadInfo::Url(meta.payload_id()));
                            e.transfer_metadata = Some(metadata);
                        },
                        true,
                    )
                    .await;
                }
                text_metadata::Type::PhoneNumber
                | text_metadata::Type::Address
                | text_metadata::Type::Text => {
                    let metadata = TransferMetadata {
                        id: self.state.id.clone(),
                        source: self.state.remote_device_info.clone(),
                        payload_kind: TransferPayloadKind::Text,
                        payload_preview: Some(meta.text_title.clone().unwrap_or_default()),
                        pin_code: self.state.pin_code.clone(),
                        payload: Default::default(),
                        total_bytes: Default::default(),
                        ack_bytes: Default::default(),
                    };

                    info!("Asking for user consent: {:?}", metadata);
                    self.update_state(
                        |e| {
                            e.text_payload = Some(TextPayloadInfo::Text(meta.payload_id()));
                            e.transfer_metadata = Some(metadata);
                        },
                        true,
                    )
                    .await;
                }
                text_metadata::Type::Unknown => {
                    // Reject transfer
                    self.reject_transfer(Some(
						sharing_nearby::connection_response_frame::Status::UnsupportedAttachmentType,
					))
					.await?;
                }
            }
        } else if introduction.wifi_credentials_metadata.len() == 1 {
            trace!("process_introduction: handling wifi_credentials_metadata");
            let meta = introduction.wifi_credentials_metadata.first().unwrap();

            let metadata = TransferMetadata {
                id: self.state.id.clone(),
                source: self.state.remote_device_info.clone(),
                payload_kind: TransferPayloadKind::WiFi,
                payload_preview: Some(meta.ssid.clone().unwrap_or_default()),
                pin_code: self.state.pin_code.clone(),
                payload: Default::default(),
                total_bytes: Default::default(),
                ack_bytes: Default::default(),
            };

            self.update_state(
                |e| {
                    e.text_payload = Some(TextPayloadInfo::Wifi((
                        meta.payload_id(),
                        meta.ssid().to_owned(),
                        meta.security_type(),
                    )));
                    e.transfer_metadata = Some(metadata);
                },
                true,
            )
            .await;
        } else {
            // Reject transfer
            self.reject_transfer(Some(
                sharing_nearby::connection_response_frame::Status::UnsupportedAttachmentType,
            ))
            .await?;
        }

        Ok(())
    }

    /// Tell the peer we are leaving, without waiting on a stuck link: the session ends locally
    /// (state, partial files) whether or not the frame goes out.
    async fn disconnection_best_effort(&mut self) {
        match tokio::time::timeout(DISCONNECT_GRACE, self.disconnection()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => debug!("disconnection frame not sent: {e}"),
            Err(_) => debug!("disconnection frame not sent within {DISCONNECT_GRACE:?}"),
        }
    }

    async fn disconnection(&mut self) -> Result<(), anyhow::Error> {
        let frame = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::Disconnection.into(),
                ),
                disconnection: Some(location_nearby_connections::DisconnectionFrame {
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };

        if self.state.encryption_done {
            self.encrypt_and_send(&frame).await
        } else {
            self.send_frame(frame.encode_to_vec()).await
        }
    }

    async fn accept_transfer(&mut self) -> Result<(), anyhow::Error> {
        let ids: Vec<i64> = self.state.transferred_files.keys().cloned().collect();
        let mut taken: HashSet<PathBuf> = self
            .state
            .transferred_files
            .values()
            .map(|f| f.file_url.clone())
            .collect();

        for id in ids {
            let mfi = self.state.transferred_files.get_mut(&id).unwrap();

            // Never truncate an existing file: one may have appeared under this name while the
            // user was deciding (or a symlink planted there). Take the next free name instead.
            let (path, file) = create_received_file(&mfi.file_url, &taken)?;
            info!("Created file: {:?}", path);
            if path != mfi.file_url {
                info!("{:?} appeared while waiting for consent; writing {:?}", mfi.file_url, path);
                rename_announced_file(&mut self.state.transfer_metadata, &mfi.file_url, &path);
                mfi.file_url = path.clone();
                taken.insert(path);
            }
            mfi.file = Some(file);
        }

        let frame = sharing_nearby::Frame {
            version: Some(sharing_nearby::frame::Version::V1.into()),
            v1: Some(sharing_nearby::V1Frame {
                r#type: Some(sharing_nearby::v1_frame::FrameType::Response.into()),
                connection_response: Some(sharing_nearby::ConnectionResponseFrame {
                    status: Some(sharing_nearby::connection_response_frame::Status::Accept.into()),
                }),
                ..Default::default()
            }),
        };

        self.send_encrypted_frame(&frame).await?;

        self.update_state(
            |e| {
                e.state = TransferState::ReceivingFiles;
            },
            true,
        )
        .await;

        Ok(())
    }

    async fn reject_transfer(
        &mut self,
        reason: Option<sharing_nearby::connection_response_frame::Status>,
    ) -> Result<(), anyhow::Error> {
        let sreason = if let Some(r) = reason {
            r
        } else {
            sharing_nearby::connection_response_frame::Status::Reject
        };

        let frame = sharing_nearby::Frame {
            version: Some(sharing_nearby::frame::Version::V1.into()),
            v1: Some(sharing_nearby::V1Frame {
                r#type: Some(sharing_nearby::v1_frame::FrameType::Response.into()),
                connection_response: Some(sharing_nearby::ConnectionResponseFrame {
                    status: Some(sreason.into()),
                }),
                ..Default::default()
            }),
        };

        self.send_encrypted_frame(&frame).await?;

        Ok(())
    }

    async fn finalize_key_exchange(
        &mut self,
        raw_peer_key: GenericPublicKey,
    ) -> Result<(), anyhow::Error> {
        let peer_p256_key = raw_peer_key
            .ec_p256_public_key
            .ok_or_else(|| anyhow!("Missing required fields"))?;

        let mut bytes = vec![0x04];
        // Ensure no more than 32 bytes for the keys
        if peer_p256_key.x.len() > 32 {
            bytes.extend_from_slice(&peer_p256_key.x[peer_p256_key.x.len() - 32..]);
        } else {
            bytes.extend_from_slice(&peer_p256_key.x);
        }
        if peer_p256_key.y.len() > 32 {
            bytes.extend_from_slice(&peer_p256_key.y[peer_p256_key.y.len() - 32..]);
        } else {
            bytes.extend_from_slice(&peer_p256_key.y);
        }

        let encoded_point = EncodedPoint::from_bytes(bytes)?;
        let peer_key = PublicKey::from_encoded_point(&encoded_point).unwrap();
        let priv_key = self.state.private_key.as_ref().unwrap();

        let dhs = diffie_hellman(priv_key.to_nonzero_scalar(), peer_key.as_affine());
        let derived_secret = Sha256::digest(dhs.raw_secret_bytes());

        let mut ukey_info: Vec<u8> = vec![];
        ukey_info.extend_from_slice(self.state.client_init_msg_data.as_ref().unwrap());
        ukey_info.extend_from_slice(self.state.server_init_data.as_ref().unwrap());

        let auth_label = "UKEY2 v1 auth".as_bytes();
        let next_label = "UKEY2 v1 next".as_bytes();

        let auth_string = hkdf_extract_expand(auth_label, &derived_secret, &ukey_info, 32)?;
        let next_secret = hkdf_extract_expand(next_label, &derived_secret, &ukey_info, 32)?;

        let salt_hex = "82AA55A0D397F88346CA1CEE8D3909B95F13FA7DEB1D4AB38376B8256DA85510";
        let salt =
            hex::decode(salt_hex).map_err(|e| anyhow!("Failed to decode salt_hex: {}", e))?;

        let d2d_client = hkdf_extract_expand(&salt, &next_secret, "client".as_bytes(), 32)?;
        let d2d_server = hkdf_extract_expand(&salt, &next_secret, "server".as_bytes(), 32)?;

        let key_salt_hex = "BF9D2A53C63616D75DB0A7165B91C1EF73E537F2427405FA23610A4BE657642E";
        let key_salt = hex::decode(key_salt_hex)
            .map_err(|e| anyhow!("Failed to decode key_salt_hex: {}", e))?;

        let client_key = hkdf_extract_expand(&key_salt, &d2d_client, "ENC:2".as_bytes(), 32)?;
        let client_hmac_key = hkdf_extract_expand(&key_salt, &d2d_client, "SIG:1".as_bytes(), 32)?;
        let server_key = hkdf_extract_expand(&key_salt, &d2d_server, "ENC:2".as_bytes(), 32)?;
        let server_hmac_key = hkdf_extract_expand(&key_salt, &d2d_server, "SIG:1".as_bytes(), 32)?;

        self.update_state(
            |e| {
                e.decrypt_key = Some(client_key);
                e.recv_hmac_key = Some(client_hmac_key);
                e.encrypt_key = Some(server_key);
                e.send_hmac_key = Some(server_hmac_key);
                e.pin_code = Some(to_four_digit_string(&auth_string));
                e.encryption_done = true;
            },
            false,
        )
        .await;

        info!("Pin code: {:?}", self.state.pin_code);

        Ok(())
    }

    async fn send_ukey2_alert(&mut self, atype: AlertType) -> Result<(), anyhow::Error> {
        let alert = Ukey2Alert {
            r#type: Some(atype.into()),
            error_message: None,
        };

        let data = Ukey2Message {
            message_type: Some(atype.into()),
            message_data: Some(alert.encode_to_vec()),
        };

        self.send_frame(data.encode_to_vec()).await
    }

    async fn send_encrypted_frame(
        &mut self,
        frame: &sharing_nearby::Frame,
    ) -> Result<(), anyhow::Error> {
        let frame_data = frame.encode_to_vec();
        let body_size = frame_data.len();

        let payload_header = PayloadHeader {
            id: Some(rand::rng().random_range(i64::MIN..i64::MAX)),
            r#type: Some(payload_header::PayloadType::Bytes.into()),
            total_size: Some(body_size as i64),
            is_sensitive: Some(false),
            ..Default::default()
        };

        let transfer = PayloadTransferFrame {
            packet_type: Some(PacketType::Data.into()),
            payload_chunk: Some(PayloadChunk {
                offset: Some(0),
                flags: Some(0),
                body: Some(frame_data),
            }),
            payload_header: Some(payload_header.clone()),
            ..Default::default()
        };

        let wrapper = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::PayloadTransfer.into(),
                ),
                payload_transfer: Some(transfer),
                ..Default::default()
            }),
        };

        // Encrypt and send offline
        self.encrypt_and_send(&wrapper).await?;

        // Send lastChunk
        let transfer = PayloadTransferFrame {
            packet_type: Some(PacketType::Data.into()),
            payload_chunk: Some(PayloadChunk {
                offset: Some(body_size as i64),
                flags: Some(1), // lastChunk
                body: Some(vec![]),
            }),
            payload_header: Some(payload_header),
            ..Default::default()
        };

        let wrapper = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::PayloadTransfer.into(),
                ),
                payload_transfer: Some(transfer),
                ..Default::default()
            }),
        };

        // Encrypt and send offline
        self.encrypt_and_send(&wrapper).await?;

        Ok(())
    }

    async fn encrypt_and_send(&mut self, frame: &OfflineFrame) -> Result<(), anyhow::Error> {
        let d2d_msg = DeviceToDeviceMessage {
            sequence_number: Some(self.get_server_seq_inc().await),
            message: Some(frame.encode_to_vec()),
        };

        let key = self.state.encrypt_key.as_ref().unwrap();
        let msg_data = d2d_msg.encode_to_vec();
        let iv = gen_random(16);

        let mut cipher = Cipher::new_256(&key[..AES_256_KEY_LEN].try_into().unwrap());
        cipher.set_auto_padding(true);
        let encrypted = cipher.cbc_encrypt(&iv, &msg_data);

        let hb = HeaderAndBody {
            body: encrypted,
            header: Header {
                encryption_scheme: EncScheme::Aes256Cbc.into(),
                signature_scheme: SigScheme::HmacSha256.into(),
                iv: Some(iv),
                public_metadata: Some(
                    GcmMetadata {
                        r#type: Type::DeviceToDeviceMessage.into(),
                        version: Some(1),
                    }
                    .encode_to_vec(),
                ),
                ..Default::default()
            },
        };

        let mut hmac = HmacSha256::new_from_slice(self.state.send_hmac_key.as_ref().unwrap())?;
        hmac.update(&hb.encode_to_vec());
        let result = hmac.finalize();

        let smsg = SecureMessage {
            header_and_body: hb.encode_to_vec(),
            signature: result.into_bytes().to_vec(),
        };

        self.send_frame(smsg.encode_to_vec()).await?;

        Ok(())
    }

    async fn send_keepalive(&mut self, ack: bool) -> Result<(), anyhow::Error> {
        let ack_frame = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(location_nearby_connections::v1_frame::FrameType::KeepAlive.into()),
                keep_alive: Some(KeepAliveFrame { ack: Some(ack) }),
                ..Default::default()
            }),
        };

        if self.state.encryption_done {
            self.encrypt_and_send(&ack_frame).await
        } else {
            self.send_frame(ack_frame.encode_to_vec()).await
        }
    }

    async fn send_frame(&mut self, data: Vec<u8>) -> Result<(), anyhow::Error> {
        let length = data.len();

        // Prepare length prefix in big-endian format
        let length_bytes = [
            (length >> 24) as u8,
            (length >> 16) as u8,
            (length >> 8) as u8,
            length as u8,
        ];

        let mut prefixed_length = Vec::with_capacity(length + 4);
        prefixed_length.extend_from_slice(&length_bytes);
        prefixed_length.extend_from_slice(&data);

        write_all_or_stall(&mut self.socket, &prefixed_length).await?;

        Ok(())
    }

    async fn get_server_seq_inc(&mut self) -> i32 {
        self.update_state(
            |e| {
                e.server_seq += 1;
            },
            false,
        )
        .await;

        self.state.server_seq
    }

    async fn get_client_seq_inc(&mut self) -> i32 {
        self.update_state(
            |e| {
                e.client_seq += 1;
            },
            false,
        )
        .await;

        self.state.client_seq
    }

    async fn update_state<F>(&mut self, f: F, inform: bool)
    where
        F: FnOnce(&mut InnerState),
    {
        f(&mut self.state);

        if !inform {
            return;
        }

        trace!("Sending msg into the channel");
        let _ = self.sender.send(ChannelMessage {
            id: self.state.id.clone(),
            msg: channel::Message::Client(MessageClient {
                kind: TransferKind::Inbound,
                state: Some(self.state.state.clone()),
                metadata: self.state.transfer_metadata.clone(),
                transport: self.state.transport.clone(),
            }),
        });
        // Add a small sleep timer to allow the Tokio runtime to have
        // some spare time to process channel's message. Otherwise it
        // get spammed by new requests. Currently set to 10 micro secs.
        tokio::time::sleep(SANITY_DURATION).await;
    }
}

#[cfg(all(feature = "experimental", target_os = "linux"))]
impl InboundRequest<crate::hdl::MigratableStream> {
    /// Run the bandwidth upgrade (`try_bwu`) and report the link the transfer ends up on.
    pub async fn do_bwu(&mut self) -> Result<(), anyhow::Error> {
        use crate::hdl::TransportReason;
        let expected = self.bwu_expected_medium();
        let current = self.state.transport.as_ref().map_or(TransportMedium::Ble, |t| t.medium);
        let r = self.try_bwu().await;
        // The upgrade has its own timeouts and can take longer than IDLE_TIMEOUT.
        self.last_activity = tokio::time::Instant::now();
        let transport = match &r {
            Ok(None) => {
                let medium = match &self.hotspot {
                    Some(h) if h.0.wifi_direct => TransportMedium::WifiDirect,
                    Some(_) => TransportMedium::WifiHotspot,
                    None => TransportMedium::WifiLan,
                };
                let reason = match medium {
                    TransportMedium::WifiHotspot if expected == TransportMedium::WifiDirect => {
                        Some(TransportReason::LinkStartFailed(
                            "Wi-Fi Direct group failed, see journalctl -u quickshare-ap".into(),
                        ))
                    }
                    TransportMedium::WifiLan if !crate::hdl::hotspot_available() => {
                        Some(TransportReason::HelperMissing)
                    }
                    _ => None,
                };
                Some(TransportInfo::new(medium, expected, reason))
            }
            Ok(Some(reason)) => Some(TransportInfo::new(current, expected, Some(reason.clone()))),
            // The Bluetooth link itself is gone: nothing to report, the transfer ends.
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::UnexpectedEof) =>
            {
                None
            }
            Err(e) => Some(TransportInfo::new(
                current,
                expected,
                Some(TransportReason::LinkStartFailed(e.to_string())),
            )),
        };
        if let Some(t) = transport {
            t.log();
            self.update_state(|e| e.transport = Some(t), true).await;
        }
        r.map(|_| ())
    }

    /// The best link this session's upgrade can reach (see `bwu_wants_hotspot`).
    fn bwu_expected_medium(&self) -> TransportMedium {
        if !self.bwu_wants_hotspot() {
            TransportMedium::WifiLan
        } else if crate::hdl::helper_unit("quickshare-ap", "QSD_AP_UNIT").is_some() {
            TransportMedium::WifiDirect
        } else {
            TransportMedium::WifiHotspot
        }
    }

    /// Why the phone didn't come over: it never listed the medium we offered, or `other`.
    fn bwu_failure_reason(
        &self,
        offered: TransportMedium,
        other: crate::hdl::TransportReason,
    ) -> crate::hdl::TransportReason {
        let listed = offered.to_upgrade().is_some_and(|m| self.peer_mediums.contains(&(m as i32)));
        if !self.peer_mediums.is_empty() && !listed {
            crate::hdl::TransportReason::PeerUnsupported
        } else {
            other
        }
    }

    /// Run the Wi-Fi bandwidth upgrade: offer a TCP path over the (encrypted) BLE
    /// channel, accept the phone, exchange the plaintext CLIENT_INTRODUCTION/ACK,
    /// drain the BLE channel, then swap the socket to TCP so the (large) payload
    /// streams over Wi-Fi with the same keys/sequence numbers. On failure the
    /// session stays on BLE — never worse than BLE-only — and the reason is returned.
    async fn try_bwu(&mut self) -> Result<Option<crate::hdl::TransportReason>, anyhow::Error> {
        use crate::hdl::TransportReason;
        use location_nearby_connections::bandwidth_upgrade_negotiation_frame::EventType;

        // Which path: a hotspot we host (started in the background, see hotspot_task) or the
        // shared Wi-Fi. QSD_BWU_PORT fixes the listening port (firewalls).
        let hotspot_task = self.hotspot_task.take();
        let use_hotspot = hotspot_task.is_some();
        let port: u16 = std::env::var("QSD_BWU_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(0);
        let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
        let port = listener.local_addr()?.port();

        let accept_timeout = if use_hotspot {
            use location_nearby_connections::bandwidth_upgrade_negotiation_frame::{
                UpgradePathInfo,
                upgrade_path_info::{Medium, WifiDirectCredentials, WifiHotspotCredentials},
            };
            let hs = match hotspot_task.expect("checked").await {
                Ok(Ok(hs)) => hs,
                Ok(Err(e)) => {
                    warn!("BWU: couldn't start a hotspot ({e}); staying on Bluetooth");
                    return Ok(Some(TransportReason::LinkStartFailed(e.to_string())));
                }
                Err(e) => {
                    warn!("BWU: hotspot task failed ({e}); staying on Bluetooth");
                    return Ok(Some(TransportReason::LinkStartFailed(e.to_string())));
                }
            };
            info!(
                "BWU: offering {} upgrade: {} (gateway {}:{port}, {} MHz)",
                if hs.wifi_direct { "WIFI_DIRECT" } else { "WIFI_HOTSPOT" },
                hs.ssid,
                hs.gateway,
                hs.frequency
            );
            let info = if hs.wifi_direct {
                UpgradePathInfo {
                    medium: Some(Medium::WifiDirect.into()),
                    wifi_direct_credentials: Some(WifiDirectCredentials {
                        ssid: Some(hs.ssid.clone()),
                        password: Some(hs.password.clone()),
                        port: Some(port as i32),
                        frequency: Some(hs.frequency),
                        gateway: Some(hs.gateway.to_string()),
                    }),
                    supports_client_introduction_ack: Some(true),
                    ..Default::default()
                }
            } else {
                UpgradePathInfo {
                    medium: Some(Medium::WifiHotspot.into()),
                    wifi_hotspot_credentials: Some(WifiHotspotCredentials {
                        ssid: Some(hs.ssid.clone()),
                        password: Some(hs.password.clone()),
                        port: Some(port as i32),
                        gateway: Some(hs.gateway.to_string()),
                        frequency: Some(hs.frequency),
                    }),
                    supports_client_introduction_ack: Some(true),
                    ..Default::default()
                }
            };
            self.hotspot = Some(crate::hdl::HotspotGuard(hs));
            self.send_upgrade_path(info).await?;
            // Joining a new network takes the phone a few seconds.
            Duration::from_secs(30)
        } else {
            // Offer WIFI_LAN over the encrypted BLE channel.
            self.send_upgrade_path_available(port).await?;
            Duration::from_secs(15)
        };

        // Wait for the phone to connect over TCP; if it doesn't, stay on BLE. Keep reading the
        // BLE channel meanwhile: a phone that can't join reports UPGRADE_FAILURE (after ~10 s)
        // and we stop waiting right away. The length prefix is read with cancel-safe single
        // reads (as in handle()), so a TCP accept winning the race loses no bytes.
        let offered = match &self.hotspot {
            Some(h) if h.0.wifi_direct => TransportMedium::WifiDirect,
            Some(_) => TransportMedium::WifiHotspot,
            None => TransportMedium::WifiLan,
        };
        let deadline = tokio::time::Instant::now() + accept_timeout;
        let mut tcp = loop {
            tokio::select! {
                r = listener.accept() => match r {
                    Ok((s, peer)) => {
                        info!("BWU: phone connected over TCP from {peer}");
                        break s;
                    }
                    Err(e) => {
                        warn!("BWU: accept failed ({e}); staying on BLE");
                        return Ok(Some(TransportReason::LinkStartFailed(e.to_string())));
                    }
                },
                _ = tokio::time::sleep_until(deadline) => {
                    warn!("BWU: no TCP upgrade within timeout; staying on BLE");
                    return Ok(Some(self.bwu_failure_reason(offered, TransportReason::Timeout)));
                }
                n = self.socket.read(&mut self.len_buf[self.len_have..]) => {
                    let n = n?;
                    if n == 0 {
                        return Err(anyhow!(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)));
                    }
                    self.len_have += n;
                    if self.len_have < 4 {
                        continue;
                    }
                    self.len_have = 0;
                    let offline = self.read_encrypted_offline_frame_body(self.len_buf).await?;
                    let event = offline
                        .v1
                        .as_ref()
                        .and_then(|v| v.bandwidth_upgrade_negotiation.as_ref())
                        .map(|b| b.event_type());
                    match event {
                        Some(EventType::UpgradeFailure) => {
                            warn!("BWU: the phone couldn't join the upgrade link; staying on BLE");
                            return Ok(Some(
                                self.bwu_failure_reason(offered, TransportReason::PeerJoinFailed),
                            ));
                        }
                        Some(other) => debug!("BWU: event {other:?} while waiting for the phone"),
                        None => self.process_offline_frame(offline).await?,
                    }
                }
            }
        };

        // Plaintext CLIENT_INTRODUCTION → CLIENT_INTRODUCTION_ACK on the new socket.
        let intro = read_frame_from(&mut tcp).await?;
        if let Ok(f) = OfflineFrame::decode(&*intro) {
            debug!(
                "BWU: TCP intro frame type={:?}",
                f.v1.as_ref().map(|v| v.r#type())
            );
        }
        send_frame_on(&mut tcp, &Self::bwu_ack_frame().encode_to_vec()).await?;

        // Drain the BLE channel: our LAST_WRITE, then read the peer's control frames
        // (advancing client_seq) until it's safe to close the prior channel.
        self.encrypt_and_send(&Self::bwu_frame(
            EventType::LastWriteToPriorChannel,
            None,
            None,
        ))
        .await?;
        // Bounded by time, not by frame count: when the upgrade happens mid-transfer the phone
        // keeps streaming payload chunks over Bluetooth until its LAST_WRITE, and closing the old
        // channel before that makes the phone abort the upgrade.
        let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let left = drain_deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                warn!("BWU drain: no SAFE_TO_CLOSE from the phone within 15 s");
                break;
            }
            let offline = match tokio::time::timeout(left, self.read_encrypted_offline_frame()).await
            {
                Ok(Ok(f)) => f,
                _ => break,
            };
            let frame_type = offline.v1.as_ref().map(|v| v.r#type());
            if frame_type
                != Some(
                    location_nearby_connections::v1_frame::FrameType::BandwidthUpgradeNegotiation,
                )
            {
                // The phone keeps sending normal frames (paired-key, etc.) over BLE
                // until its LAST_WRITE — process them so the sharing handshake
                // continues correctly after the swap.
                if let Err(e) = self.process_offline_frame(offline).await {
                    debug!("BWU drain: error processing non-BWU frame: {e}");
                }
                continue;
            }
            let event = offline
                .v1
                .as_ref()
                .and_then(|v| v.bandwidth_upgrade_negotiation.as_ref())
                .map(|b| b.event_type());
            match event {
                Some(EventType::LastWriteToPriorChannel) => {
                    debug!("BWU drain: peer LAST_WRITE → sending SAFE_TO_CLOSE");
                    let _ = self
                        .encrypt_and_send(&Self::bwu_frame(
                            EventType::SafeToClosePriorChannel,
                            None,
                            None,
                        ))
                        .await;
                }
                Some(EventType::SafeToClosePriorChannel) => {
                    debug!("BWU drain: peer SAFE_TO_CLOSE → done");
                    break;
                }
                other => debug!("BWU drain: event {other:?}"),
            }
        }

        // Tell the phone the prior (BLE) channel is closing so it stops pausing the
        // new channel and resumes immediately (avoids a ~10s phone-side timeout).
        // Sent plaintext (unencrypted) per the protocol, and given a moment to flush
        // through the weave bridge before we drop the BLE side.
        let disc = OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::Disconnection.into(),
                ),
                disconnection: Some(location_nearby_connections::DisconnectionFrame {
                    request_safe_to_disconnect: Some(false),
                    ack_safe_to_disconnect: Some(false),
                }),
                ..Default::default()
            }),
        };
        let _ = self.send_frame(disc.encode_to_vec()).await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Swap to the TCP channel; the payload loop resumes over Wi-Fi.
        self.socket = crate::hdl::MigratableStream::Tcp(tcp);
        info!(
            "BWU: upgraded to {}; payload continues over TCP",
            match &self.hotspot {
                Some(h) if h.0.wifi_direct => "our Wi-Fi Direct group",
                Some(_) => "our Wi-Fi hotspot",
                None => "Wi-Fi LAN",
            }
        );
        Ok(None)
    }
}
